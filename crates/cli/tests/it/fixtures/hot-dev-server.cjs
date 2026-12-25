// Generates an exact expected sequence on both streams across a brain switch.
const { createServer } = require('node:http');
const { writeFileSync } = require('node:fs');

let pairs = 0;
function emitPair() {
  pairs += 1;
  process.stdout.write('stdout-hot-' + pairs + '\n');
  process.stderr.write('stderr-hot-' + pairs + '\n');
}
let heartbeat;

const server = createServer((req, res) => {
  if (req.method === 'POST' && req.url === '/freeze') {
    clearInterval(heartbeat);
    // Flush a final explicit witness when the replacement brain is serving.
    emitPair();
    res.end(String(pairs));
  } else if (req.method === 'POST' && req.url === '/finish') {
    clearInterval(heartbeat);
    res.end('finishing original daemon', () => server.close());
  } else if (req.url === '/pid') {
    res.end(String(process.pid));
  } else {
    res.end('synthetic dev server');
  }
}).listen(0, '127.0.0.1', function () {
  writeFileSync('hot-dev-port.txt', String(this.address().port));
  emitPair();
  heartbeat = setInterval(emitPair, 100);
});
