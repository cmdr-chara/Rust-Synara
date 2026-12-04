import { test } from '@e2e-dev/desktop';
import { expect } from 'e2e';
import { killOrphanBackends, waitRail } from './helpers';

test.beforeEach(async ({ app }) => {
  killOrphanBackends();
  await app.open();
});

test.afterEach(async () => {
  killOrphanBackends();
});

test('mind surface renders memory search', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Mind').tap();
  await expect(screen.getByRole('textbox', 'Search memories')).toBeVisible({ timeout: 10000 });
});

test('mind search accepts input', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Mind').tap();
  const search = screen.getByRole('textbox', 'Search memories');
  await expect(search).toBeVisible({ timeout: 10000 });
  await search.fill('deployment runbook');
  await expect(search).toHaveValue('deployment runbook', { timeout: 5000 });
});

test('code review surface renders PR search', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Code review').tap();
  await expect(screen.getByRole('textbox', 'Search or paste a PR link')).toBeVisible({ timeout: 10000 });
});

test('projects surface renders search field', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Projects').tap();
  await expect(screen.getByRole('textbox').first()).toBeVisible({ timeout: 10000 });
});

test('inbox surface renders sign in when logged out', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Inbox').tap();
  await expect(screen.getByRole('button', 'Sign in')).toBeVisible({ timeout: 10000 });
});

test('studio surface opens without crashing the shell', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Studio').tap();
  await new Promise(r => setTimeout(r, 1500));
  await expect(screen.getByRole('button', 'Toggle sidebar')).toBeVisible();
  await expect(screen.getByRole('button', 'Studio')).toBeVisible();
});

test('tasks and automations surfaces open cleanly', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Tasks').tap();
  await new Promise(r => setTimeout(r, 1200));
  await expect(screen.getByRole('button', 'Toggle sidebar')).toBeVisible();
  await screen.getByRole('button', 'Automations').tap();
  await new Promise(r => setTimeout(r, 1200));
  await expect(screen.getByRole('button', 'Toggle sidebar')).toBeVisible();
});
