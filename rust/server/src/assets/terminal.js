// Connects the terminal on this page to a shell in the sandbox.
const terminal = new Terminal({ cursorBlink: true, fontSize: 14, fontFamily: "ui-monospace, monospace" });
const fit = new FitAddon.FitAddon();
terminal.loadAddon(fit);
terminal.open(document.getElementById("terminal"));
fit.fit();
terminal.focus();

const url = new URL(location.pathname + "/socket", location.href);
url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
url.search = new URLSearchParams({ cols: terminal.cols, rows: terminal.rows });
const socket = new WebSocket(url);
socket.binaryType = "arraybuffer";
const encoder = new TextEncoder();

socket.onmessage = (event) => terminal.write(new Uint8Array(event.data));
socket.onclose = (event) => {
  terminal.options.disableStdin = true;
  terminal.write(`\r\n[${event.reason || "the connection was lost"}. Reload this page for a new shell.]\r\n`);
};
const send = (data) => socket.readyState === WebSocket.OPEN && socket.send(data);
terminal.onData((text) => {
  // The server accepts at most 64 KB at once, and a paste can be longer.
  const bytes = encoder.encode(text);
  for (let at = 0; at < bytes.length; at += 32768) send(bytes.slice(at, at + 32768));
});
terminal.onResize(({ cols, rows }) => send(JSON.stringify({ cols, rows })));
addEventListener("resize", () => fit.fit());
