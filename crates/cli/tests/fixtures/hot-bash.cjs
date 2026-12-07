const fs = require('node:fs');
fs.appendFileSync('hot-bash-pid.txt', process.pid + '\n');
process.stdout.write('before:' + process.pid + '\n');
process.stderr.write('before-err\n');
const watch = setInterval(() => {
  if (!fs.existsSync('finish-hot-bash')) return;
  clearInterval(watch);
  process.stdout.write('after:' + process.pid + '\n');
  process.stderr.write('after-err\n');
}, 20);
