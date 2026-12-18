import { execSync } from 'node:child_process';

// The shell reuses a listening backend (managed mode only when it spawns it
// itself), but bootstrap credentials are one-time: a reused backend can never
// authenticate a new shell, and the rail never renders. Kill orphaned backends
// around every test so each launch is a fresh shell+backend pair.
export function killOrphanBackends() {
  // Only backends running on this suite's isolated home — never the
  // developer's own Synara instance.
  const home = new URL('../.runtime/home', import.meta.url).pathname;
  try {
    execSync(`pkill -f "${home}" 2>/dev/null || true`, { stdio: 'ignore' });
  } catch {
    // pkill exits 1 when nothing matched
  }
}

export async function waitRail(screen: import('e2e').Screen, timeout = 45000) {
  const { expect } = await import('e2e');
  await expect(screen.getByRole('button', 'Toggle sidebar')).toBeVisible({ timeout });
}

// Secondary destinations move into the rail for as long as they are active.
export async function openFromMore(screen: any, surface: string) {
  await screen.getByRole('button', 'More').tap();
  await screen.getByRole('button', surface).tap();
}
