import mariadb from "mariadb";
import axios from "axios";
import { program } from "commander";
import { addConnectionOptions } from "./options";

const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const PING_TIMEOUT_MS = 10_000;

type ArchiverState = {
  latestArchivedDate: number;
};

function toYyyymmddUtc(date: Date): number {
  return date.getUTCFullYear() * 10000 + (date.getUTCMonth() + 1) * 100 + date.getUTCDate();
}

function prevYyyymmddUtc(yyyymmdd: number): number {
  const year = Math.floor(yyyymmdd / 10000);
  const month = Math.floor((yyyymmdd % 10000) / 100);
  const day = yyyymmdd % 100;
  const date = new Date(Date.UTC(year, month - 1, day));
  date.setUTCDate(date.getUTCDate() - 1);
  return toYyyymmddUtc(date);
}

// After UTC date YYYYMMDD starts, YYYYMMDD - 1 (previous day) is expected to be archived
// once gracePeriodHours have passed. Until then, the previous expected date still applies.
function expectedArchivedDate(now: Date, gracePeriodHours: number): number {
  const adjusted = new Date(now.getTime() - gracePeriodHours * 60 * 60 * 1000);
  return prevYyyymmddUtc(toYyyymmddUtc(adjusted));
}

async function main() {
  addConnectionOptions(program, true, false, false);
  program
    .option("-i --interval <interval>", "healthcheck interval (seconds)", "3600")
    .option("-g --grace-period <hours>", "grace period (hours)", "3")
    .requiredOption("-p --profile <profile>", "archiver profile")
    .requiredOption("-u --ping-url <url>", "healthchecks.io ping URL");

  const options = program.parse().opts();

  const interval = Number(options.interval) * 1000;
  const gracePeriodHours = Number(options.gracePeriod);
  const profile = options.profile as string;
  const pingUrl = options.pingUrl as string;

  const pool = mariadb.createPool({
    host: options.mariadbHost,
    port: Number(options.mariadbPort),
    user: options.mariadbUser,
    password: options.mariadbPassword,
    database: options.mariadbDatabase,
    connectionLimit: 2,
    bigIntAsNumber: true, // all referencing BigInt fields <= Number.MAX_SAFE_INTEGER
  });

  let running = true;

  // graceful shutdown
  process.on("SIGINT", async () => {
    console.info("SIGINT");
    running = false;
    console.info("close pool...");
    await pool.end();
    process.exit(0);
  });

  console.info("start healthcheck loop...");
  while (running) {
    console.info("healthcheck...");

    let db: mariadb.Connection | undefined;
    try {
      db = await pool.getConnection();

      const rows = await db.query<ArchiverState[]>(
        "SELECT latestArchivedDate FROM admArchiverState WHERE profile = ?",
        [profile],
      );
      if (rows.length === 0) {
        throw new Error(`admArchiverState not found for profile=${profile}`);
      }

      const latestArchivedDate = rows[0].latestArchivedDate;
      const expectedDate = expectedArchivedDate(new Date(), gracePeriodHours);
      const healthy = latestArchivedDate >= expectedDate;

      console.info("profile", profile, "latestArchivedDate", latestArchivedDate, "expected", expectedDate, healthy ? "healthy" : "unhealthy");

      if (healthy) {
        await axios.get(pingUrl, { timeout: PING_TIMEOUT_MS });
        console.info("ping sent");
      }
    } catch (err) {
      console.error(err);
    } finally {
      db?.end();
    }

    if (!running) {
      break;
    }
    await sleep(interval);
  }
}

main();
