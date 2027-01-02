// Serve only the generated files on loopback. The guest reads its disk by range.
import { readFileSync } from "node:fs";
import { createServer } from "node:http";

const files = new Map();
for (const name of ["index.html", "main.js", "web-worker-entry.js", "web-cpu-entry.js",
                    "unkernel.wasm", "alpine.erofs"]) {
  files.set("/" + name, readFileSync("target/browser/" + name));
}
const types = { html: "text/html", js: "text/javascript", wasm: "application/wasm" };
createServer((req, res) => {
  const path = req.url === "/" ? "/index.html" : req.url;
  const data = files.get(path);
  if (!data) return res.writeHead(404).end();
  const headers = {
    "Cross-Origin-Opener-Policy": "same-origin",
    "Cross-Origin-Embedder-Policy": "require-corp",
    "Content-Type": types[path.split(".").pop()] ?? "application/octet-stream",
    "Accept-Ranges": "bytes",
    "Cache-Control": "no-store",
  };
  const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range);
  const start = range ? Number(range[1]) : 0;
  const end = Math.min(Number(range?.[2] || data.length), data.length - 1);
  if (start > end) return res.writeHead(416, { "Content-Range": "bytes */" + data.length }).end();
  if (range) headers["Content-Range"] = "bytes " + start + "-" + end + "/" + data.length;
  headers["Content-Length"] = end - start + 1;
  res.writeHead(range ? 206 : 200, headers).end(data.subarray(start, end + 1));
}).listen(4173, "127.0.0.1", () => console.log("http://127.0.0.1:4173/"));
