export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Polls `check` until it returns something truthy; errors count as "not yet". */
export async function waitFor(check, ms, what) {
  const deadline = Date.now() + ms;
  let lastError;
  while (Date.now() < deadline) {
    try {
      const value = await check();
      if (value) return value;
    } catch (error) {
      lastError = error;
    }
    await sleep(200);
  }
  const why = lastError ? `: ${lastError.message}` : '';
  throw new Error(`timed out waiting for ${what}${why}`);
}
