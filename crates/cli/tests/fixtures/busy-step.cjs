// One command of a busy child. It logs its start and its end, so that a lost or repeated command shows.
const fs = require('node:fs');
const [label, long] = process.argv.slice(2);
const log = (what) => fs.appendFileSync('busy-steps.log', `${what} ${label}\n`);
log('start');
const started = Date.now();
const watch = setInterval(() => {
  if (long ? !fs.existsSync('finish-busy-steps') : Date.now() - started < 400) return;
  clearInterval(watch);
  log('end');
  console.log('step ' + label);
}, 20);
