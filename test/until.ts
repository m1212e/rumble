/**
 * Waits until `condition` holds, for five seconds at most.
 */
export async function until(condition: () => boolean | Promise<boolean>) {
  const end = Date.now() + 5000;
  while (!(await condition())) {
    if (Date.now() > end) {
      throw new Error(`still waiting until ${condition}`);
    }

    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}
