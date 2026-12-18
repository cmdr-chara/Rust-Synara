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

test('rail exposes the main navigation', async ({ screen }) => {
  await waitRail(screen);
  for (const surface of ['Home', 'Inbox', 'Synara Design', 'Mates', 'More']) {
    await expect(screen.getByRole('button', surface), surface).toBeVisible();
  }
});

test('home shows panels and composer', async ({ screen }) => {
  await waitRail(screen);
  await expect(screen.getByRole('button', 'New thread in this workspace')).toBeVisible();
  await expect(screen.getByRole('button', 'Toggle environment panel')).toBeVisible();
  await expect(screen.getByRole('button', 'Toggle right sidebar')).toBeVisible();
  await expect(screen.getByRole('textbox', 'Message composer')).toBeVisible();
});

test('every rail surface can be opened in sequence', async ({ screen }) => {
  await waitRail(screen);
  for (const surface of ['Inbox', 'Synara Design', 'Mates', 'Home']) {
    await screen.getByRole('button', surface).tap();
    if (surface === 'Mates') {
      await expect(screen.getByText('Sign in to Synara on the computer running Mates.')).toBeVisible();
    }
    await expect(screen.getByRole('button', surface)).toBeVisible();
  }
  for (const surface of ['Spaces', 'Tasks', 'Code review', 'Automations', 'Hubs']) {
    await openFromMore(screen, surface);
    await expect(screen.getByRole('button', 'Customize…')).not.toBeVisible();
    await expect(screen.getByRole('button', surface)).toBeVisible();
  }
  await screen.getByRole('button', 'Home').tap();
  await expect(screen.getByRole('textbox', 'Message composer')).toBeVisible();
});

test('expand chats reveals the chat list toggle state', async ({ screen }) => {
  await waitRail(screen);
  const expand = screen.getByRole('button', 'Expand chats');
  await expect(expand).toBeVisible();
  await expand.tap();
  await expect(screen.getByRole('button', 'Collapse chats')).toBeVisible({ timeout: 5000 });
});
