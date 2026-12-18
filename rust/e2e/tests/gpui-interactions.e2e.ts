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

test('composer accepts typed input', async ({ screen }) => {
  await waitRail(screen);
  const box = screen.getByRole('textbox').first();
  await expect(box).toBeVisible();
  await box.fill('hello synara');
  await expect(box).toHaveValue('hello synara');
});

test('sidebar toggle keeps the icon rail and stays operable', async ({ screen }) => {
  await waitRail(screen);
  // upstream behavior: the toggle collapses the sidebar panel, not the icon rail
  await screen.getByRole('button', 'Toggle sidebar').tap();
  await new Promise(r => setTimeout(r, 600));
  await expect(screen.getByRole('button', 'Home')).toBeVisible();
  await screen.getByRole('button', 'Toggle sidebar').tap();
  await expect(screen.getByRole('button', 'Home')).toBeVisible({ timeout: 5000 });
});

test('workspace and account actions are exposed and help opens settings', async ({ screen }) => {
  await waitRail(screen);
  for (const action of ['New thread in this workspace', 'Account', 'Report a bug']) {
    await expect(screen.getByRole('button', action)).toBeVisible();
  }
  await screen.getByRole('button', 'Help').tap();
  await screen.getByRole('button', 'Keyboard shortcuts').tap();
  await expect(screen.getByRole('textbox', 'Search settings')).toBeVisible();
  await screen.getByRole('button', 'Close settings').tap();
  await expect(screen.getByRole('textbox', 'Message composer')).toBeVisible();
});

test('environment panel toggles', async ({ screen }) => {
  await waitRail(screen);
  const toggle = screen.getByRole('button', 'Toggle environment panel');
  await toggle.tap();
  await expect(screen.getByRole('button', 'Local Servers')).toBeVisible();
  await toggle.tap();
  await expect(screen.getByRole('button', 'Local Servers')).not.toBeVisible();
});

test('right sidebar opens the panel chooser and a browser tab', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Toggle right sidebar').tap();
  await screen.getByRole('button', 'Open Browser').tap();
  await expect(screen.getByRole('button', 'Close panel')).toBeVisible();
  await screen.getByRole('button', 'Collapse panel').tap();
  await expect(screen.getByRole('button', 'Close panel')).not.toBeVisible();
});

test('expand chats then collapse returns to baseline', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Expand chats').tap();
  await expect(screen.getByRole('button', 'Collapse chats')).toBeVisible({ timeout: 5000 });
  await screen.getByRole('button', 'Collapse chats').tap();
  await expect(screen.getByRole('button', 'Expand chats')).toBeVisible({ timeout: 5000 });
});

test('general settings update the draft mode, clock and live power status', async ({ screen }) => {
  await waitRail(screen);
  const button = (name: string) => screen.getByRole('button', name);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await button('General').tap();

  await button('Default thread mode').tap();
  await button('New worktree').tap();
  await expect(button('Reset New threads to default')).toBeVisible();
  await button('Reset New threads to default').tap();
  await expect(button('Reset New threads to default')).not.toBeVisible();

  await button('Timestamp format').tap();
  await button('12-hour').tap();
  await expect(screen.getByText('12-hour')).toBeVisible();
  await button('Timestamp format').tap();
  await button('24-hour').tap();
  await expect(screen.getByText('24-hour')).toBeVisible();
  await expect(button('Reset Time format to default')).toBeVisible();
  await button('Reset Time format to default').tap();
  await expect(screen.getByText('System default')).toBeVisible();

  await button('Keep computer awake: Agent').tap();
  await expect(screen.getByText('Agent · Idle')).toBeVisible();
  await button('Keep computer awake: On').tap();
  await expect(screen.getByText('On · Active')).toBeVisible();
  await button('Reset Keep computer awake to default').tap();
  await expect(screen.getByText('Off · Idle')).toBeVisible();
});
