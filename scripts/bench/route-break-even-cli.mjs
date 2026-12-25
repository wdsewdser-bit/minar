import { readFile } from "node:fs/promises";
import { stdin } from "node:process";
import { calculateRouteBreakEven } from "./route-break-even.mjs";

const usage =
  "Usage: node scripts/bench/route-break-even-cli.mjs <worksheet.json | ->\nUse - for stdin. See docs/development/benchmarks-tools.md.";
const args = process.argv.slice(2);
if (args.length === 1 && ["--help", "-h"].includes(args[0])) {
  console.log(usage);
} else if (args.length !== 1 || (args[0].startsWith("-") && args[0] !== "-")) {
  console.error(usage);
  process.exitCode = 2;
} else {
  try {
    let raw;
    if (args[0] === "-") {
      stdin.setEncoding("utf8");
      raw = "";
      for await (const chunk of stdin) raw += chunk;
    } else {
      raw = await readFile(args[0], "utf8");
    }
    let input;
    try {
      input = JSON.parse(raw.replace(/^\uFEFF/, ""));
    } catch {
      throw new TypeError("Input is not valid JSON.");
    }
    console.log(JSON.stringify(calculateRouteBreakEven(input), null, 2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
