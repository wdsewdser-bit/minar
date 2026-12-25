// One command of a busy child: a short one, or a long one that runs until there is a file finish-busy-steps. It logs its
// start and its end, so that a lost or a repeated command shows.
const { appendFileSync, existsSync } = require("node:fs");

const [label, long] = process.argv.slice(2);
const log = (what) => appendFileSync("busy-steps.log", `${what} ${label}\n`);
log("start");
const started = Date.now();
const watch = setInterval(() => {
  if (long ? !existsSync("finish-busy-steps") : Date.now() - started < 400) return;
  clearInterval(watch);
  log("end");
  console.log("step " + label);
}, 20);
