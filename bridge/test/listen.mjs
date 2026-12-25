import { once } from "node:events";
import http from "node:http";

/**
 * The ports above 1023 that fetch refuses (https://fetch.spec.whatwg.org/#port-blocking). A system whose range of
 * automatic ports starts low hands them out as well.
 */
const REFUSED = new Set([
  1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
]);

/** Starts the server on a local port that the system chooses and that fetch accepts, and returns its address. */
export async function listen(server) {
  for (;;) {
    await once(server.listen(0, "127.0.0.1"), "listening");
    const { port } = server.address();
    if (!REFUSED.has(port)) return "http://127.0.0.1:" + port;
    await once(server.close(), "close");
  }
}

/** Starts an HTTP server that lives as long as the test, and returns its address. */
export async function serve(t, handler) {
  const server = http.createServer(handler);
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  return listen(server);
}

/** A port for a program that wants to be told one: free now, and accepted by fetch and browsers. */
export async function freePort() {
  const server = http.createServer();
  const { port } = new URL(await listen(server));
  await once(server.close(), "close");
  return Number(port);
}
