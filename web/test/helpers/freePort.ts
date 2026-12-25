import { createServer } from "node:http";
import type { AddressInfo } from "node:net";

/** A port of 127.0.0.1 that nobody uses right now, and that fetch and browsers connect to: they refuse some, such as 6667. */
export async function freePort(): Promise<number> {
  const probe = createServer((_request, response) => response.end());
  await new Promise<void>((resolve, reject) => probe.once("error", reject).listen(0, "127.0.0.1", resolve));
  const { port } = probe.address() as AddressInfo;
  const reachable = await fetch(`http://127.0.0.1:${port}`).then(
    () => true,
    () => false,
  );
  probe.closeAllConnections();
  await new Promise((resolve) => probe.close(resolve));
  return reachable ? port : freePort();
}
