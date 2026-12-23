// The dev server for one test, on a port the system picks: Windows refuses some fixed ones.
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const serverJs = fileURLToPath(new URL('../../dev/server.mjs', import.meta.url));

export async function startDevServer(t) {
  return (await spawnDevServer(t)).base;
}

// Also hands back the process, for a test that takes the PC away.
export async function spawnDevServer(t) {
  const server = spawn(process.execPath, [serverJs, '0'], { stdio: ['ignore', 'pipe', 'inherit'] });
  t.after(() => server.kill());
  const ready = await new Promise((resolve, reject) => {
    server.stdout.once('data', (data) => resolve(String(data)));
    server.once('exit', (code) => reject(new Error(`the dev server exited with ${code}`)));
  });
  return { server, base: `http://127.0.0.1:${/localhost:(\d+)/.exec(ready)[1]}` };
}
