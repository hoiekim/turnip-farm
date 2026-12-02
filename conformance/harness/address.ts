/**
 * Whether this host can open an IPv6 socket: on `::` with IPv6-only off, a
 * port check covers IPv4 and IPv6 at once (see ports.ts).
 */
import net from "node:net";

let ipv6: Promise<boolean> | undefined;

/** Whether this host can listen on `::`. */
export const canListenOnIpv6 = (): Promise<boolean> =>
  (ipv6 ??= new Promise((resolve) => {
    const server = net.createServer();
    server.once("error", () => resolve(false));
    server.listen({ port: 0, host: "::", ipv6Only: false }, () => server.close(() => resolve(true)));
  }));
