import { test } from '@e2e-dev/desktop';
import { execFileSync } from 'node:child_process';
import { expect } from 'e2e';
import { killOrphanBackends, waitRail } from './helpers';

test.beforeEach(async ({ app, screen }) => {
  killOrphanBackends();
  await app.open();
  await waitRail(screen);
  await screen.getByRole('button', 'Synara Design').tap();
  await screen.getByRole('button', 'Open local canvas').tap();
  await expect(screen.getByText('Preview')).toBeVisible();
});

test.afterEach(async () => {
  killOrphanBackends();
});

test('page actions rename a page and select its neighbour after deletion', async ({ screen }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('Pages').tap();
  await button('New page').tap();
  await expect(button('Page 2')).toBeVisible();
  await button('Page options').first().tap();
  await button('Rename page').tap();
  await screen.getByRole('textbox', 'Page name').fill('Campaign');
  await button('Save name').tap();
  await button('Campaign').tap();
  await button('Page options').first().tap();
  await button('Delete page').tap();
  await button('Confirm delete').tap();
  await expect(button('Page 2')).toBeVisible();
  await expect(button('Campaign')).not.toBeVisible();
});

test('comments can be answered, resolved, reopened and removed', async ({ screen }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('Comments').tap();
  await button('Reply').tap();
  await screen.getByRole('textbox', 'Reply').fill('Checked on desktop');
  await button('Post').tap();
  await expect(screen.getByText('Checked on desktop')).toBeVisible();
  await button('Resolve').tap();
  await button('Reopen').tap();
  await expect(button('Resolve')).toBeVisible();
  await button('Delete').tap();
  await expect(screen.getByText('No comments on this page')).toBeVisible();
});

test('the text inspector and keyboard share formatting and PNG copy', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('Design beside your agents').tap();
  await button('Bold').tap();
  await expect(button('Weight 400')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+b');
  await expect(button('Weight 700')).toBeVisible();
  await button('Letter spacing 0').tap();
  await screen.getByRole('textbox', 'Letter spacing').fill('1.5');
  await desktop.keyboard.press('Enter');
  await expect(button('Letter spacing 1.5')).toBeVisible();
  await desktop.keyboard.press('Alt+r');
  await expect(screen.getByText('Copied React CSS')).toBeVisible();
  const paste = () => execFileSync('pbpaste', { encoding: 'utf8' });
  expect(paste()).toContain('letterSpacing');
  expect(paste()).toContain('Design beside your agents');
  await desktop.keyboard.press('Alt+t');
  await expect(screen.getByText('Copied Tailwind')).toBeVisible();
  expect(paste()).toContain('className=');
  for (const [format, fragment] of [['React CSS', 'letterSpacing'], ['Tailwind', 'className=']]) {
    await button('Actions for Design beside your agents').tap();
    await screen.getByRole('menuitem', 'Copy as').tap();
    await screen.getByRole('menuitem', format).tap();
    await expect(screen.getByText('Copied ' + format)).toBeVisible();
    expect(paste()).toContain(fragment);
  }
  await desktop.keyboard.press('ControlOrMeta+Shift+c');
  await expect(screen.getByText('Copied PNG')).toBeVisible();
  const formats = execFileSync('osascript', ['-e', 'clipboard info'], { encoding: 'utf8' });
  expect(formats).toContain('PNGf');
});

test('layers collapse, lock and copy through the native clipboard', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('Collapse').first().tap();
  await button('Expand').first().tap();
  await button('Lock').first().tap();
  await button('Unlock').first().tap();
  await button('Desktop Hero').first().tap();
  await desktop.keyboard.press('ControlOrMeta+c');
  await desktop.keyboard.press('ControlOrMeta+v');
  await expect(button('Desktop Hero copy').first()).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+z');
  await expect(button('Desktop Hero copy').first()).not.toBeVisible();
  execFileSync('pbcopy', { input: '<b>External title</b>' });
  await desktop.keyboard.press('ControlOrMeta+v');
  await expect(button('<b>External title</b>')).toBeVisible();
  await expect(button('Desktop Hero copy').first()).not.toBeVisible();
});
