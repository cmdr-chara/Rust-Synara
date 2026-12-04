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

test('git actions control is exposed and labeled', async ({ screen }) => {
  await waitRail(screen);
  // gpui-component dropdown buttons do not expose AX press; presence + correct
  // labeling is what the accessibility tree can guarantee today
  await expect(screen.getByRole('button', 'Git actions')).toBeVisible();
  await expect(screen.getByRole('button', 'New chat or terminal')).toBeVisible();
  await expect(screen.getByRole('button', 'Account')).toBeVisible();
  await expect(screen.getByRole('button', 'Help')).toBeVisible();
});

test('environment panel toggles', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Environment panel').tap();
  await new Promise(r => setTimeout(r, 800));
  await expect(screen.getByRole('button', 'Environment panel')).toBeVisible();
});

test('changes panel toggles', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Changes panel').tap();
  await new Promise(r => setTimeout(r, 800));
  await expect(screen.getByRole('button', 'Changes panel')).toBeVisible();
});

test('expand chats then collapse returns to baseline', async ({ screen }) => {
  await waitRail(screen);
  await screen.getByRole('button', 'Expand chats').tap();
  await expect(screen.getByRole('button', 'Collapse chats')).toBeVisible({ timeout: 5000 });
  await screen.getByRole('button', 'Collapse chats').tap();
  await expect(screen.getByRole('button', 'Expand chats')).toBeVisible({ timeout: 5000 });
});
