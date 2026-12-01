// Merges Playwright JSON reports into one (their suites and errors) for matrix.mjs:
//
//   node merge.mjs out.json in.json [in.json ...]
//
// A missing input is skipped. interop/run.sh merges its WAN, mDNS and peer runs; CI's
// interop-gate job (test-env.yml) merges the shards' interop-results.json.
import { existsSync, readFileSync, writeFileSync } from "node:fs";

const [out, ...ins] = process.argv.slice(2);
const reports = ins.filter((f) => existsSync(f)).map((f) => JSON.parse(readFileSync(f, "utf8")));
const merged = { ...(reports[0] || {}), suites: reports.flatMap((r) => r.suites || []) };
merged.errors = reports.flatMap((r) => r.errors || []);
writeFileSync(out, JSON.stringify(merged));
