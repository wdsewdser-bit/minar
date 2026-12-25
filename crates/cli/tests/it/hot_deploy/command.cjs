// A command that the model starts in the background. A second start would add a line to command-pid.txt. It runs until
// there is a file finish-command. With a file with-child it starts another program, which never ends by itself.
const { spawn } = require("node:child_process");
const { appendFileSync, existsSync } = require("node:fs");

if (existsSync("with-child")) {
  const code = "require('node:fs').writeFileSync('child-pid.txt', String(process.pid)); setInterval(() => {}, 500);";
  spawn(process.execPath, ["-e", code], { stdio: ["ignore", "inherit", "inherit"] }).once("error", (error) => {
    throw error;
  });
}
appendFileSync("command-pid.txt", process.pid + "\n");
process.stdout.write("before:" + process.pid + "\n");
process.stderr.write("before-err\n");
const watch = setInterval(() => {
  if (!existsSync("finish-command")) return;
  clearInterval(watch);
  process.stdout.write("after:" + process.pid + "\n");
  process.stderr.write("after-err\n");
}, 20);
