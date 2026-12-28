import { fileURLToPath } from "node:url";

/**
 * Runs `test/fixtures/<fixture>.ts` in a process of its own, for cases that
 * can crash the engine or hang: a crashed engine stays down for the whole
 * process. Returns the JSON the fixture printed as its last line. `env` adds
 * to the environment of this process.
 */
export async function isolated(
  fixture: string,
  args: string[] = [],
  { ms = 15_000, env = {} }: { ms?: number; env?: Record<string, string> } = {},
): Promise<any> {
  const file = fileURLToPath(
    new URL(`./fixtures/${fixture}.ts`, import.meta.url),
  );

  const child = Bun.spawn([process.execPath, file, ...args], {
    // Bun passes the environment the process started with unless told
    env: { ...process.env },
    stdout: "pipe",
    stderr: "pipe",
    env: { ...process.env, ...env },
  });

  let late = false;
  const timer = setTimeout(() => {
    late = true;
    child.kill("SIGKILL");
  }, ms);

  const [out, err] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ]);

  clearTimeout(timer);

  const last = out.trim().split("\n").at(-1);
  if (late || !last?.startsWith("{")) {
    const reason = late ? `did not finish in ${ms} ms` : "printed no JSON";
    throw new Error(`fixture ${fixture} ${args.join(" ")} ${reason}: ${err}`);
  }

  return JSON.parse(last);
}
