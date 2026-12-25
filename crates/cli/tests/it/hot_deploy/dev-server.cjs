// A dev server that writes numbered lines on both streams all the time, so that a line lost in a switch shows.
const { createServer } = require("node:http");
const { writeFileSync } = require("node:fs");

let pairs = 0;
function emitPair() {
  pairs += 1;
  process.stdout.write("stdout-hot-" + pairs + "\n");
  process.stderr.write("stderr-hot-" + pairs + "\n");
}
let heartbeat;

const server = createServer((req, res) => {
  if (req.method === "POST" && req.url === "/freeze") {
    clearInterval(heartbeat);
    // The new server must see this last pair as well.
    emitPair();
    res.end(String(pairs));
  } else if (req.method === "POST" && req.url === "/finish") {
    clearInterval(heartbeat);
    res.end("the dev server ends", () => server.close());
  } else {
    res.end(String(process.pid));
  }
}).listen(0, "127.0.0.1", () => {
  writeFileSync("dev-port.txt", String(server.address().port));
  emitPair();
  heartbeat = setInterval(emitPair, 100);
});
