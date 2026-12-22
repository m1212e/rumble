/** Like es-toolkit's `delay`, without keeping the process alive. */
export function sleep(ms: number) {
  return new Promise<void>((resolve) => {
    // longer than setTimeout's limit would fire at once
    const timer: any = setTimeout(resolve, Math.min(ms, 2 ** 31 - 1));
    timer?.unref?.();
  });
}
