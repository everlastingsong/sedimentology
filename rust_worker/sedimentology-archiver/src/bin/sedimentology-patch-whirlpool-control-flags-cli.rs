use std::str::FromStr;

use anchor_lang::{AccountDeserialize, AccountSerialize};
use base64::prelude::{Engine as _, BASE64_STANDARD};
use clap::Parser;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use mysql::prelude::*;
use mysql::*;
use sedimentology_archiver::schema::WhirlpoolStateAccount;
use sedimentology_archiver::gzip::finish_gzip;
use sedimentology_archiver::{command, date, io};
use serde::{Deserialize, Serialize};
use whirlpool_base::state::{Whirlpool, WhirlpoolControlFlags};

#[derive(Debug, Deserialize, Serialize)]
struct PubkeyAndDataBase64 {
    pubkey: String,
    data_base64: String,
}

// initialize_pool_v2 / initialize_pool_with_adaptive_fee derive Whirlpool.control_flags
// from TokenBadge.attribute_require_non_transferable_position. A tx-replayer bug skipped
// loading those TokenBadge accounts, so replayed states stored control_flags = 0.
// Replay itself is unaffected, but the archived state is no longer an on-chain snapshot.
//
// Only these three pools were initialized while the bug was present, and on-chain they
// all have REQUIRE_NON_TRANSFERABLE_POSITION. control_flags are set at initialization
// and are not updated later, so the same value is applied to every snapshot after the
// pool exists.
const PATCH_POOLS: [&str; 3] = [
    "2ddJzwkyNBiB3FEC14XjrQDzjfWqx74LbdavCCk19CHi", // initialized 2025-10-16
    "4cBYLejqaQ7uRY1N4wdBXtrKhkMnPz441Lk3p4bbjVD9", // initialized 2026-05-21
    "CVJrqxBDzD2C8gNFssMxuuKinfQeQ8bj6H2tVdJU6DJw", // initialized 2026-05-21
];

#[derive(Parser, Debug)]
struct Args {
    #[clap(long, id = "mariadb-host", default_value = "localhost")]
    mariadb_host: Option<String>,

    #[clap(long, id = "mariadb-port", default_value = "3306")]
    mariadb_port: Option<u16>,

    #[clap(long, id = "mariadb-user", default_value = "root")]
    mariadb_user: Option<String>,

    #[clap(long, id = "mariadb-password", default_value = "password")]
    mariadb_password: Option<String>,

    #[clap(long, id = "mariadb-database", default_value = "whirlpool")]
    mariadb_database: Option<String>,

    // rclone copyto <localfile> <rclone-remote-path>/<filename>
    // e.g. r2:sedimentology/alpha
    #[clap(long, id = "rclone-remote-path", required_unless_present = "skip-upload")]
    rclone_remote_path: Option<String>,

    #[clap(long, id = "working-directory", required_unless_present = "skip-upload")]
    working_directory: Option<String>,

    #[clap(long, id = "skip-upload")]
    skip_upload: bool,

    // Inclusive start date (yyyymmdd)
    #[clap(id = "start-yyyymmdd")]
    start_yyyymmdd: String,

    // Inclusive end date (yyyymmdd)
    #[clap(id = "end-yyyymmdd")]
    end_yyyymmdd: String,
}

fn main() {
    let args = Args::parse();
    let mariadb_url = format!(
        "mysql://{}:{}@{}:{}/{}",
        args.mariadb_user.unwrap(),
        args.mariadb_password.unwrap(),
        args.mariadb_host.unwrap(),
        args.mariadb_port.unwrap(),
        args.mariadb_database.unwrap()
    );
    let pool = Pool::new(mariadb_url.as_str()).unwrap();
    let mut conn = pool.get_conn().unwrap();

    let start_yyyymmdd = parse_yyyymmdd(&args.start_yyyymmdd);
    let end_yyyymmdd = parse_yyyymmdd(&args.end_yyyymmdd);
    assert!(
        start_yyyymmdd <= end_yyyymmdd,
        "start-yyyymmdd must be <= end-yyyymmdd"
    );

    let skip_upload = args.skip_upload;
    let rclone_remote_path = args.rclone_remote_path;
    let working_directory = args.working_directory;

    let mut processing_yyyymmdd = start_yyyymmdd;
    while processing_yyyymmdd <= end_yyyymmdd {
        println!("processing {} ...", processing_yyyymmdd);

        patch_state_of_date(processing_yyyymmdd, &mut conn);
        if skip_upload {
            println!("{} skipping rclone upload", processing_yyyymmdd);
        } else {
            upload_state_of_date(
                processing_yyyymmdd,
                working_directory.as_ref().unwrap(),
                rclone_remote_path.as_ref().unwrap(),
                &mut conn,
            );
        }

        println!("processed {}", processing_yyyymmdd);

        if processing_yyyymmdd == end_yyyymmdd {
            break;
        }
        processing_yyyymmdd = date::next_yyyymmdd_date(processing_yyyymmdd);
    }
}

fn parse_yyyymmdd(value: &str) -> u32 {
    let yyyymmdd = u32::from_str(value).unwrap();
    let year = (yyyymmdd / 10000) as i32;
    let month = (yyyymmdd % 10000) / 100;
    let day = yyyymmdd % 100;
    chrono::NaiveDate::from_ymd_opt(year, month, day)
        .unwrap_or_else(|| panic!("invalid yyyymmdd: {}", value));
    yyyymmdd
}

fn fetch_state_accounts(yyyymmdd_date: u32, database: &mut PooledConn) -> Vec<WhirlpoolStateAccount> {
    let account_compressed_data: Option<Vec<u8>> = database
        .exec_first(
            "SELECT accountCompressedData FROM states WHERE date = :d",
            params! {
                "d" => yyyymmdd_date,
            },
        )
        .unwrap();
    let account_compressed_data = account_compressed_data.unwrap();

    let account_data_gz = GzDecoder::new(account_compressed_data.as_slice());
    let mut account_csv_reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(account_data_gz);

    account_csv_reader
        .deserialize::<PubkeyAndDataBase64>()
        .map(|row| {
            let row = row.unwrap();
            let data = BASE64_STANDARD.decode(row.data_base64).unwrap();
            WhirlpoolStateAccount {
                pubkey: row.pubkey,
                data,
            }
        })
        .collect()
}

fn update_state_accounts(
    yyyymmdd_date: u32,
    accounts: &Vec<WhirlpoolStateAccount>,
    database: &mut PooledConn,
) {
    // AccountMap -> base58,base64 csv -> gzip encoded
    let encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(encoder);

    for account in accounts {
        let row = PubkeyAndDataBase64 {
            pubkey: account.pubkey.clone(),
            data_base64: BASE64_STANDARD.encode(&account.data),
        };
        writer.serialize(row).unwrap();
    }

    let account_compressed_data = finish_gzip(writer);

    database
        .exec_drop(
            "UPDATE states SET accountCompressedData = :a WHERE date = :d",
            params! {
                "d" => yyyymmdd_date,
                "a" => account_compressed_data,
            },
        )
        .unwrap();
    assert_eq!(
        database.affected_rows(),
        1,
        "states row not updated for {}",
        yyyymmdd_date
    );
}

fn patch_state_of_date(yyyymmdd_date: u32, database: &mut PooledConn) {
    let mut accounts = fetch_state_accounts(yyyymmdd_date, database);
    let mut patched_count = 0;

    for pool in PATCH_POOLS {
        match accounts.iter_mut().find(|account| account.pubkey == pool) {
            None => {
                println!("{} pool {} is not created yet, skip", yyyymmdd_date, pool);
            }
            Some(account) => {
                let changed = patch_whirlpool_control_flags(&mut account.data);
                if changed {
                    println!(
                        "{} patched pool {} control_flags to {}",
                        yyyymmdd_date,
                        pool,
                        WhirlpoolControlFlags::REQUIRE_NON_TRANSFERABLE_POSITION.bits()
                    );
                    patched_count += 1;
                } else {
                    println!(
                        "{} pool {} control_flags already set",
                        yyyymmdd_date, pool
                    );
                }
            }
        }
    }

    if patched_count == 0 {
        println!("{} no pool updated, skip writing states", yyyymmdd_date);
        return;
    }

    println!(
        "{} writing patched state back to states ({} pool(s) updated) ...",
        yyyymmdd_date, patched_count
    );
    update_state_accounts(yyyymmdd_date, &accounts, database);
    println!("{} wrote patched state back to states", yyyymmdd_date);
}

fn patch_whirlpool_control_flags(data: &mut Vec<u8>) -> bool {
    let mut whirlpool = Whirlpool::try_deserialize(&mut data.as_slice()).unwrap();

    // Newly created pools store control_flags in reward_infos[1].extension.
    // Unmigrated pools still keep the old reward authority bytes there.
    assert_eq!(
        whirlpool.reward_infos[2].extension, [0u8; 32],
        "whirlpool is not migrated; control_flags cannot be patched"
    );

    let mut segment = whirlpool.extension_segment_primary();
    let expected = WhirlpoolControlFlags::REQUIRE_NON_TRANSFERABLE_POSITION;
    if segment.control_flags() == expected {
        return false;
    }

    segment.control_flags = expected.bits();
    whirlpool.reward_infos[1].extension = segment.to_bytes();

    let original_len = data.len();
    let mut serialized = Vec::new();
    whirlpool.try_serialize(&mut serialized).unwrap();
    assert_eq!(serialized.len(), original_len);
    *data = serialized;
    true
}

fn upload_state_of_date(
    yyyymmdd_date: u32,
    working_directory: &String,
    rclone_remote_path: &String,
    database: &mut PooledConn,
) {
    let state_file_tmpfile = format!("{}/whirlpool-state-{}.json.gz", working_directory, yyyymmdd_date);
    println!("{} exporting state to tmp file ...", yyyymmdd_date);
    io::export_state(yyyymmdd_date, &state_file_tmpfile, database);
    let state_hash = command::sha256sum(&state_file_tmpfile);
    println!("{} state_hash = {}", yyyymmdd_date, state_hash);

    let yyyy = yyyymmdd_date.to_string().chars().take(4).collect::<String>();
    let mmdd = yyyymmdd_date.to_string().chars().skip(4).collect::<String>();
    let state_file_dest = format!(
        "{}/{}/{}/whirlpool-state-{}.json.gz",
        rclone_remote_path, yyyy, mmdd, yyyymmdd_date
    );

    println!("{} uploading {} to {} ...", yyyymmdd_date, state_file_tmpfile, state_file_dest);
    command::rclone_copyto(&state_file_tmpfile, &state_file_dest);

    let state_file_verify = format!(
        "{}/whirlpool-state-{}.json.gz.verify",
        working_directory, yyyymmdd_date
    );
    println!("{} downloading {} to {} ...", yyyymmdd_date, state_file_dest, state_file_verify);
    command::rclone_copyto(&state_file_dest, &state_file_verify);

    println!("{} verifying ...", yyyymmdd_date);
    let state_verify_hash = command::sha256sum(&state_file_verify);
    assert!(
        state_hash == state_verify_hash,
        "state_hash != state_verify_hash"
    );

    std::fs::remove_file(&state_file_tmpfile).unwrap();
    std::fs::remove_file(&state_file_verify).unwrap();
    println!("{} uploaded state", yyyymmdd_date);
}
