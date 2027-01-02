import { createKernel } from "unkernel/web";

async function run() {
  if (!crossOriginIsolated) throw new Error("Serve with COOP and COEP enabled");
  const vm = await createKernel({
    worker: true,
    cpus: 4,
    memoryMiB: 256,
    distro: new URL("./alpine.erofs", location.href),
  });
  try {
    const system = await vm.exec("uname", ["-sm"]);
    const result = await vm.exec("tr", ["a-z", "A-Z"], { input: "hello\n" });
    const failure = await vm.exec("sh", ["-c", "echo fail >&2; exit 7"]);
    return [system, result, failure];
  } finally {
    await vm.stop();
  }
}

const output = document.querySelector("#output")!;
run().then(
  results => { output.textContent = JSON.stringify(results, null, 2); },
  error => { output.textContent = String(error); },
);
