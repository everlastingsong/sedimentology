use std::thread::sleep;
use std::time::Duration;
use ctrlc;
use replay_engine::block_time::solana_mainnet_block_time_for_transaction_execution;
use replay_engine::types::Slot;
use std::sync::mpsc::channel;
use chrono::{Utc, TimeZone};

use mysql::*;
use clap::Parser;

use replay_engine::replay_engine::ReplayEngine;
use replay_engine::decoded_instructions::DecodedInstruction::{ProgramDeployInstruction, WhirlpoolInstruction};

mod io;
mod date;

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
}

fn main() {
    // connect to mariadb
    let args = Args::parse();
    let mariadb_url = format!("mysql://{}:{}@{}:{}/{}",
                      args.mariadb_user.unwrap(),
                      args.mariadb_password.unwrap(),
                      args.mariadb_host.unwrap(),
                      args.mariadb_port.unwrap(),
                      args.mariadb_database.unwrap());
    let pool = Pool::new(mariadb_url.as_str()).unwrap();
    let mut conn = pool.get_conn().unwrap();

    // initial state loading
    let initial_latest_replayed_date = io::fetch_latest_replayed_date(&mut conn);
    println!("latest_replayed_date = {}", initial_latest_replayed_date);

    let state = io::fetch_state(initial_latest_replayed_date, &mut conn);
    let initial_slot = state.slot;
    println!("state.slot = {:?}", state.slot);
    println!("state.block_height = {:?}", state.block_height);
    println!("state.block_time = {:?}", state.block_time);
    println!("state.program_data = {:?}", state.program_data.len());
    println!("state.accounts");

    // build replay engine
    let mut replay_engine = ReplayEngine::new(
        Slot::new(
            state.slot,
            state.block_height,
            state.block_time,
        ),
        state.program_data,
        state.accounts,
    );

    // setup handler for graceful shutdown
    let (tx, rx) = channel();
    ctrlc::set_handler(move || {
        println!("received Ctrl-C!");
        tx.send(()).unwrap();
    }).expect("Error setting Ctrl-C handler");

    // replay loop
    let mut processing_yyyymmdd_date = initial_latest_replayed_date;
    let fetch_chunk_size = 1024u16;
    let sleep_duration = Duration::from_secs(10);
    loop {
        // graceful shutdown
        let should_shutdown = rx.try_recv().is_ok();
        if should_shutdown {
            println!("shutting down ...");
            break;
        }

        // fetch next slots
        println!("fetching next slots start_slot = {}({}) ...",
            replay_engine.get_slot().slot,
            Utc.timestamp_opt(replay_engine.get_slot().block_time, 0).unwrap().format("%Y/%m/%d %T").to_string()
        );

        let mut next_slots = io::fetch_next_slot_infos(replay_engine.get_slot().slot, fetch_chunk_size, &mut conn);
        let is_full_fetch = next_slots.len() == fetch_chunk_size as usize;

        assert_eq!(next_slots[0].slot, replay_engine.get_slot().slot);
        next_slots.remove(0);

        if next_slots.len() == 0 {
            println!("no more slots to replay now");
        } else {
            println!("replaying {} slots ...", next_slots.len());
        }

        // process each slot
        for slot in next_slots {
            assert!(slot.block_height == replay_engine.get_slot().block_height + 1, "block_height is not sequential!");

            let block_time_for_transaction_execution = solana_mainnet_block_time_for_transaction_execution(
                slot.slot,
                slot.block_time,
                replay_engine.get_slot().block_time,
            );

            // Date assignment policy:
            // A slot belongs to the date of its block time for transaction execution (exec time),
            // i.e. the timestamp observed by the transactions in that block, NOT the block time recorded in the block.
            // Before Alpenglow, exec time == recorded block time of the current block.
            // After Alpenglow, exec time == recorded block time of the parent block (the first Alpenglow block is hardcoded).
            // Therefore, a block whose recorded block time is on the next day can still belong to the current day
            // if its transactions observed a block time on the current day.
            // State is saved when the exec-time date changes, so the saved state is the last slot of the previous date.

            // save state if date is changing
            let block_time_for_transaction_execution_unixtime_date = date::truncate_unixtime_to_date(block_time_for_transaction_execution);
            let block_time_for_transaction_execution_yyyymmdd_date = date::convert_unixtime_to_yyyymmdd(block_time_for_transaction_execution_unixtime_date);
            if block_time_for_transaction_execution_yyyymmdd_date != processing_yyyymmdd_date {
                let processing_unixtime_date = date::convert_yyyymmdd_to_unixtime(processing_yyyymmdd_date);
                assert!(date::is_next_date(processing_unixtime_date, block_time_for_transaction_execution_unixtime_date), "date is not sequential!");

                println!("changing date from {}({}) to {}({})",
                    processing_yyyymmdd_date,
                    processing_unixtime_date,
                    block_time_for_transaction_execution_yyyymmdd_date,
                    block_time_for_transaction_execution_unixtime_date
                );

                if replay_engine.get_slot().slot > initial_slot {
                    println!("saving state of {} ...", processing_yyyymmdd_date);
                    println!("last slot of {} is {:?}", processing_yyyymmdd_date, replay_engine.get_slot());

                    io::advance_replayer_state(
                        processing_yyyymmdd_date,
                        replay_engine.get_slot(),
                        replay_engine.get_program_data(),
                        replay_engine.get_accounts(),
                        &mut conn
                    ).unwrap();

                    println!("saved state of {}", processing_yyyymmdd_date);
                }

                processing_yyyymmdd_date = block_time_for_transaction_execution_yyyymmdd_date;
            }

            // replay instructions in the slot
            let ixs_in_slot = io::fetch_instructions_in_slot(slot.slot, &mut conn);
            // PoH/Alpenglow block time handling
            replay_engine.update_slot(slot.slot, slot.block_height, block_time_for_transaction_execution);
            for ix in ixs_in_slot {
                match ix.ix {
                    ProgramDeployInstruction(deploy_instruction) => {
                        replay_engine.update_program_data(deploy_instruction.program_data);
                    }
                    WhirlpoolInstruction(whirlpool_instruction) => {
                        let result = replay_engine.replay_instruction(&whirlpool_instruction);
                        if result.is_err() {
                            println!("failed slot = {}, ix  = {:?}", slot.slot, whirlpool_instruction);
                            panic!("replay failed");
                        }
                    }
                }
            }
            // PoH/Alpenglow block time handling
            let block_time_recorded_in_the_block = slot.block_time;
            replay_engine
                .update_slot(slot.slot, slot.block_height, block_time_recorded_in_the_block);
        }

        if !is_full_fetch {
            println!("sleeping for {} seconds ...", sleep_duration.as_secs());
            sleep(sleep_duration);
        }
    }
}
