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

test('rail exposes the main navigation', async ({ screen }) => {
  await waitRail(screen);
  for (const surface of ['Home', 'Inbox', 'Projects', 'Mind', 'Tasks', 'Code review', 'Automations', 'Studio']) {
    await expect(screen.getByRole('button', surface), surface).toBeVisible();
  }
});

test('home shows panels and composer', async ({ screen }) => {
  await waitRail(screen);
  await expect(screen.getByRole('button', 'Git actions')).toBeVisible();
  await expect(screen.getByRole('button', 'Environment panel')).toBeVisible();
  await expect(screen.getByRole('button', 'Changes panel')).toBeVisible();
  await expect(screen.getByRole('textbox').first()).toBeVisible();
});

test('every rail surface can be opened in sequence', async ({ screen }) => {
  await waitRail(screen);
  for (const surface of ['Inbox', 'Projects', 'Mind', 'Tasks', 'Code review', 'Automations', 'Studio', 'Home']) {
    await screen.getByRole('button', surface).tap();
    await new Promise(r => setTimeout(r, 600));
    await expect(screen.getByRole('button', surface), `${surface} still in rail after open`).toBeVisible();
  }
  await expect(screen.getByRole('button', 'Toggle sidebar')).toBeVisible();
});

test('expand chats reveals the chat list toggle state', async ({ screen }) => {
  await waitRail(screen);
  const expand = screen.getByRole('button', 'Expand chats');
  await expect(expand).toBeVisible();
  await expand.tap();
  await expect(screen.getByRole('button', 'Collapse chats')).toBeVisible({ timeout: 5000 });
});
