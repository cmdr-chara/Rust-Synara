import { test } from '@e2e-dev/desktop';
import { expect } from 'e2e';
import { killOrphanBackends, openFromMore, waitRail } from './helpers';

test.beforeEach(async ({ app }) => {
  killOrphanBackends();
  await app.open();
});

test.afterEach(async () => {
  killOrphanBackends();
});

test('sidebar opens project and thread search', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Search threads').tap();
  await expect(screen.getByRole('textbox', 'Search chats or run a command')).toBeVisible({ timeout: 10000 });
});

test('project and thread search accepts input', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Search threads').tap();
  const search = screen.getByRole('textbox', 'Search chats or run a command');
  await expect(search).toBeVisible({ timeout: 10000 });
  await search.fill('deployment runbook');
  await expect(search).toHaveValue('deployment runbook', { timeout: 5000 });
});

test('code review surface renders PR search', async ({ screen }) => {
  await waitRail(screen);
  await openFromMore(screen, 'Code review');
  await expect(screen.getByRole('textbox', 'Search or paste a PR link')).toBeVisible({ timeout: 10000 });
});

test('tasks surface exposes list and kanban modes', async ({ screen }) => {
  await waitRail(screen);
  await openFromMore(screen, 'Tasks');
  await expect(screen.getByRole('textbox', 'New task')).toBeVisible();
  await screen.getByRole('button', 'Kanban view').tap();
  await screen.getByRole('button', 'List view').tap();
  await expect(screen.getByRole('textbox', 'New task')).toBeVisible();
});

test('inbox surface renders sign in when logged out', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Inbox').tap();
  await expect(screen.getByRole('button', 'Sign in')).toBeVisible({ timeout: 10000 });
});

test('design without the development flag opens a local preview', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Synara Design').tap();
  await screen.getByRole('button', 'Open local canvas').tap();
  await expect(screen.getByText('Preview')).toBeVisible();
  await expect(screen.getByRole('button', 'New frame')).toBeVisible();
});

test('tasks and automations surfaces open cleanly', async ({ screen }) => {
  await waitRail(screen);
  await openFromMore(screen, 'Tasks');
  await expect(screen.getByRole('button', 'List view')).toBeVisible();
  await openFromMore(screen, 'Automations');
  await expect(screen.getByRole('button', 'Refresh')).toBeVisible();
  await screen.getByRole('button', 'New automation').first().tap();
  await expect(screen.getByRole('button', 'Cancel')).toBeVisible();
});
