const { spawn, spawnSync } = require("node:child_process");
const { mkdtempSync, mkdirSync, readFileSync } = require("node:fs");
const { createConnection, createServer } = require("node:net");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");

const repo = resolve(__dirname, "../..");
const pg = join(repo, "audit/tools/postgres/bin/bin");
const mongod =
  process.env.NOVA_BENCH_MONGOD ??
  "C:/Program Files/MongoDB/Server/9.0/bin/mongod.exe";
const python = process.env.NOVA_BENCH_PYTHON ?? "python.exe";

function run(file, args) {
  const result = spawnSync(file, args, {
    cwd: repo,
    stdio: "inherit",
    windowsHide: true,
  });
  if (result.error || result.status !== 0) {
    throw result.error ?? new Error(`${file} exited with ${result.status}`);
  }
}

function reservePort() {
  return new Promise((resolvePort, reject) => {
    const socket = createServer();
    socket.once("error", reject);
    socket.listen(0, "127.0.0.1", () => {
      const { port } = socket.address();
      socket.close(() => resolvePort(port));
    });
  });
}

function acceptsConnections(port) {
  return new Promise((resolveConnection) => {
    const socket = createConnection(port, "127.0.0.1");
    socket.once("error", () => resolveConnection(false));
    socket.once("connect", () => {
      socket.destroy();
      resolveConnection(true);
    });
  });
}

async function benchmark(engine, size) {
  const work = mkdtempSync(join(tmpdir(), `nova-b1718-${engine}-`));
  const out = join(repo, "audit/results/b1718", `${engine}-${size}.json`);
  const args = [
    join(repo, "audit/bench/competitive.py"),
    "--engine", engine, "--size", String(size), "--mode", "fast",
    "--workdir", work, "--out", out,
  ];
  let server;
  try {
    if (engine !== "sqlite") {
      const port = await reservePort();
      let executable;
      let serverArgs;
      if (engine === "postgres") {
        run(join(pg, "initdb.exe"), [
          "-D", work, "-U", "postgres", "-A", "trust", "--no-locale", "-E", "UTF8",
        ]);
        executable = join(pg, "postgres.exe");
        serverArgs = ["-D", work, "-h", "127.0.0.1", "-p", String(port)];
      } else {
        executable = mongod;
        serverArgs = [
          "--dbpath", work, "--bind_ip", "127.0.0.1", "--port", String(port),
          "--logpath", join(work, "mongod.log"),
        ];
      }
      server = spawn(executable, serverArgs, { stdio: "ignore", windowsHide: true });
      let startupError;
      server.once("error", (error) => { startupError = error; });
      const deadline = Date.now() + 30_000;
      while (!(await acceptsConnections(port))) {
        if (startupError) throw startupError;
        if (server.exitCode !== null || Date.now() >= deadline) {
          throw new Error(`${engine} failed to start in ${work}`);
        }
        await delay(100);
      }
      args.push("--port", String(port), "--server-pid", String(server.pid));
    }
    run(python, args);
    const result = JSON.parse(readFileSync(out, "utf8"));
    if (result.status !== "ok") throw new Error(result.error);
    for (const [metric, value] of Object.entries(result.expected)) {
      if (result.correctness[metric] !== value) {
        throw new Error(`${engine} returned the wrong ${metric} count`);
      }
    }
    if (result.correctness.rows !== size) throw new Error(`${engine} lost rows`);
  } finally {
    if (server?.pid && server.exitCode === null) {
      await new Promise((done) => {
        server.once("exit", done);
        if (engine === "postgres") {
          const stopped = spawnSync(join(pg, "pg_ctl.exe"), [
            "stop", "-D", work, "-m", "fast", "-w", "-t", "15",
          ], { stdio: "ignore", windowsHide: true });
          if (stopped.status !== 0) server.kill();
        } else {
          server.kill();
        }
      });
    }
  }
}

async function main() {
  const sizes = process.argv.length > 2
    ? process.argv.slice(2).map(Number)
    : [1000, 10000, 100000, 1000000];
  if (sizes.some((size) => !Number.isSafeInteger(size) || size <= 0)) {
    throw new Error("Pass positive integer dataset sizes");
  }
  mkdirSync(join(repo, "audit/results/b1718"), { recursive: true });
  for (const size of sizes) {
    for (const engine of ["sqlite", "mongo", "postgres"]) {
      await benchmark(engine, size);
    }
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
