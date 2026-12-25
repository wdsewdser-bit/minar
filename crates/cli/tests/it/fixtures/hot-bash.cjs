const fs = require('node:fs');
if (fs.existsSync('track-hot-child')) {
  const child = require('node:child_process').spawn(process.execPath,
    ['-e', "require('node:fs').writeFileSync('hot-bash-child-pid.txt', String(process.pid));setInterval(() => {}, 500)"],
    { stdio: ['ignore', 'inherit', 'inherit'] });
  child.once('error', err => { throw err; });
}
fs.appendFileSync('hot-bash-pid.txt', process.pid + '\n');
process.stdout.write('before:' + process.pid + '\n');
process.stderr.write('before-err\n');
const watch = setInterval(() => {
  if (!fs.existsSync('finish-hot-bash')) return;
  clearInterval(watch);
  process.stdout.write('after:' + process.pid + '\n');
  process.stderr.write('after-err\n');
}, 20);
