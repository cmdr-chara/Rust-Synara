import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { basename } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from '@e2e-dev/desktop';
import { expect } from 'e2e';
import { killOrphanBackends, waitRail } from './helpers';

const runtime = fileURLToPath(new URL('../.runtime/', import.meta.url));
const launch = runtime + 'library-launch';
let home: string;

test.beforeEach(async ({ app, screen }) => {
  killOrphanBackends();
  home = mkdtempSync(runtime + 'home/library-');
  writeFileSync(home + '/onboarding-seen', '');
  writeFileSync(home + '/tour-seen', '');
  writeFileSync(launch, `${process.pid} ${basename(home)}\n`);
  await app.open();
  await waitRail(screen);
  await screen.getByRole('button', 'Synara Design').tap();
});

test.afterEach(async ({ desktop }) => {
  try {
    await desktop.closeApp();
  } finally {
    killOrphanBackends();
    rmSync(launch, { force: true });
    if (home) rmSync(home, { recursive: true, force: true });
  }
});

test('the native context menu sets and clears a cover across reopen', async ({ screen, desktop }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await b('New canvas').tap();
  await screen.getByRole('textbox', 'Name').fill('Cover study');
  await b('Save').tap();
  await expect(b('Back to library')).toBeVisible();
  execFileSync('pbcopy', { input: 'First' });
  await desktop.keyboard.press('ControlOrMeta+v');
  await b('Layers').tap();
  await b('Actions for Frame').tap();
  await screen.getByRole('menuitem', 'Duplicate').tap();
  await expect(b('Frame copy').first()).toBeVisible();
  const library = home + '/userdata/design-canvases/library';
  const path = library + '/' + readdirSync(library).find(name => name.endsWith('.json'));
  const read = () => JSON.parse(readFileSync(path, 'utf8'));
  for (const action of ['Use as cover', 'Remove cover']) {
    await b('Actions for Frame copy').tap();
    await screen.getByRole('menuitem', action).tap();
    await b('Back to library').tap();
    await b('Open Cover study').tap();
    await b('Layers').tap();
    await expect(b('Frame copy').first()).toBeVisible();
    const work = read();
    expect(work.coverFrameId ?? null).toBe(action === 'Use as cover' ? work.pages[0].frames[1].id : null);
  }
});

test('selection export settings persist by frame and can be removed', async ({ screen, desktop }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await b('New canvas').tap();
  await screen.getByRole('textbox', 'Name').fill('Exports');
  await b('Save').tap();
  await expect(b('Back to library')).toBeVisible();
  execFileSync('pbcopy', { input: 'Poster' });
  await desktop.keyboard.press('ControlOrMeta+v');
  await b('Layers').tap();
  await b('Actions for Frame').tap();
  await screen.getByRole('menuitem', 'Duplicate').tap();
  await expect(b('Actions for Frame copy')).toBeVisible();
  await b('Add export').tap();
  await b('Export size 2x').tap();
  await screen.getByRole('textbox', 'Export size').fill('512px');
  await desktop.keyboard.press('Enter');
  await expect(b('Export suffix @512w')).toBeVisible();
  await b('Add export').tap();
  await b('Export format PNG').first().tap();
  await screen.getByRole('menuitem', 'PDF').tap();
  await b('PDF quality High').tap();
  await screen.getByRole('menuitem', 'Medium').tap();
  await expect(b('PDF quality Medium')).toBeVisible();
  await b('Back to library').tap();
  await b('Open Exports').tap();
  await b('Layers').tap();
  await b('Frame copy').first().tap();
  await expect(b('PDF quality Medium')).toBeVisible();
  await desktop.keyboard.press('End');
  await expect(b('Export size 512w')).toBeVisible();
  await b('Remove export').first().tap();
  await expect(b('PDF quality Medium')).not.toBeVisible();
  await expect(b('Export suffix @512w')).toBeVisible();
  await b('Export format PNG').tap();
  await screen.getByRole('menuitem', 'AVIF').tap();
  await expect(b('Export format AVIF')).toBeVisible();
  await desktop.keyboard.press('End');
  await b('Export selection').tap();
  await expect(screen.getByText('Exported 1 file to Desktop').first()).toBeVisible();
  const path = home + '/Desktop/Frame copy@512w.avif';
  const avif = readFileSync(path);
  expect(avif.toString('ascii', 4, 12)).toBe('ftypavif');
  const size = execFileSync('sips', ['-g', 'pixelWidth', '-g', 'pixelHeight', path], { encoding: 'utf8' });
  expect(size).toContain('pixelWidth: 512');
  expect(size).toContain('pixelHeight: 341');
});

test('canvas actions organize, export, duplicate and restore a document', async ({ screen }) => {
  const b = (label: string) => screen.getByRole('button', label);
  const action = async (label: string) => {
    await b('Canvas actions').tap();
    await b(label).tap();
  };
  const save = async (name: string) => {
    await screen.getByRole('textbox', 'Name').fill(name);
    await b('Save').tap();
  };
  await b('Files').tap();
  await b('New folder').tap();
  await save('Studio');
  await b('New canvas').tap();
  await save('Draft');
  await action('Rename and organize');
  await b('Folder').tap();
  await b('Studio').tap();
  await save('Showcase');
  await expect(screen.getByText('Showcase')).toBeVisible();
  await b('Pages').tap();
  await b('New page').tap();
  await expect(screen.getByText('Page 2')).toBeVisible();
  const output = async (label: string, name: string) => {
    await action('Export');
    await b(label).tap();
    await expect(screen.getByText('Exported 1 file to Desktop').first()).toBeVisible();
    return readFileSync(home + '/Desktop/Showcase' + name);
  };
  const pdf = await output('All pages as PDF', '.pdf');
  expect(pdf.toString('latin1')).toContain('/Count 2');
  const data = JSON.parse((await output('Export editable canvas', '.synara-canvas.json')).toString());
  expect(data.folderId).toBeTruthy();
  expect(data.pages).toHaveLength(2);
  const png = await output('Current page as PNG', '-Page 2.png');
  expect(png.readUInt32BE(16)).toBe(800);
  expect(png.readUInt32BE(20)).toBe(600);
  await action('Duplicate');
  await expect(screen.getByText('Showcase copy')).toBeVisible();
  await action('Archive');
  await expect(screen.getByText('Archived Showcase copy')).toBeVisible();
  await action('Restore');
  await b('Back to library').tap();
  await expect(b('Open Showcase copy')).toBeVisible();
});

test('plan mode shows the proposed plan and starts its implementation', async ({ screen, desktop }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await b('Home').tap();
  await b('Add attachment').tap();
  await b('Plan mode').tap();
  await b('Synara Design').tap();
  await b('New canvas').tap();
  await screen.getByRole('textbox', 'Name').fill('Plan');
  await b('Save').tap();
  await screen.getByRole('textbox', 'Canvas message').fill('Plan the palette');
  await desktop.keyboard.press('Enter');
  await expect(screen.getByText('Build palette')).toBeVisible();
  await b('Implement plan').tap();
  await expect(screen.getByText('Palette implemented').first()).toBeVisible();
  await expect(b('Implement plan')).not.toBeVisible();
});

test('canvas chat answers provider questions and handles approval', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('New canvas').tap();
  await screen.getByRole('textbox', 'Name').fill('Chat');
  await button('Save').tap();
  await button('Runtime mode').tap();
  await button('Approval required').tap();
  await screen.getByRole('textbox', 'Canvas message').fill('Ask for a palette');
  await desktop.keyboard.press('Enter');
  await button('Blue').tap();
  await button('Next').tap();
  await screen.getByRole('textbox', 'Your answer').fill('Compact');
  await button('Back').tap();
  await button('Next').tap();
  await button('Submit').tap();
  await expect(screen.getByText('echo example').first()).toBeVisible();
  await button('Allow once').tap();
  await expect(screen.getByText('Answers confirmed').first()).toBeVisible();
  await expect(screen.getByRole('textbox', 'Canvas message')).toBeVisible();
  await button('Back to chat').tap();
  await expect(button('Open full size')).toBeVisible();
  await button('Close panel').tap();
  await expect(button('Open full size')).not.toBeVisible();
  await button('Toggle right sidebar').tap();
  await button('Open Synara Design').tap();
  await expect(button('Open full size')).toBeVisible();
  await expect(screen.getByText('Answers confirmed').first()).toBeVisible();
  await button('Pages').tap();
  await button('New page').tap();
  await expect(screen.getByText('Page 2')).toBeVisible();
  await button('Open full size').tap();
  await expect(button('Back to chat')).toBeVisible();
  await expect(screen.getByText('Page 2')).toBeVisible();
  await expect(screen.getByText('Answers confirmed').first()).toBeVisible();
});

test('search spans library pages and clears the page offset', async ({ screen, desktop }) => {
  const b = (title: string) => screen.getByRole('button', title);
  await b('New canvas').tap();
  await screen.getByRole('textbox', 'Name').fill('Artwork 00');
  await b('Save').tap();
  await expect(b('Back to library')).toBeVisible();
  const library = home + '/userdata/design-canvases/library';
  const seed = JSON.parse(readFileSync(library + '/' + readdirSync(library).find(name => name.endsWith('.json')), 'utf8'));
  for (let index = 1; index <= 50; index++) {
    const id = 'art-' + index;
    const path = createHash('sha256').update(id).digest('hex') + '.json';
    const title = 'Artwork ' + String(index).padStart(2, '0');
    writeFileSync(library + '/' + path, JSON.stringify({ ...seed, id, title }));
  }
  await b('Back to library').tap();
  await b('Files').tap();
  await expect(b('Open Artwork 00')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+ArrowDown');
  await b('Next').tap();
  await expect(b('Open Artwork 50')).toBeVisible();
  await screen.getByRole('textbox', 'Search works').fill('Artwork 00');
  await expect(b('Open Artwork 00')).toBeVisible();
  await screen.getByRole('textbox', 'Search works').fill('');
  await expect(b('Open Artwork 00')).toBeVisible();
});

test('persistent library actions', async ({ screen }) => {
  const b = (title: string) => screen.getByRole('button', title);
  const save = async (name: string) => {
    await screen.getByRole('textbox', 'Name').fill(name);
    await b('Save').tap();
  };
  await b('New canvas').tap();
  await save('Sketch');
  await b('Pages').tap();
  await b('New page').tap();
  await expect(screen.getByText('Page 2')).toBeVisible();
  await b('Back to library').tap();
  await b('Actions for Sketch').tap();
  await b('Rename').tap();
  await save('Brochure');
  await b('Actions for Brochure').tap();
  await b('Duplicate').tap();
  await b('Actions for Brochure copy').tap();
  await b('Archive Brochure copy').tap();
  await b('Undo').tap();
  await expect(b('Open Brochure copy')).toBeVisible();
  await b('Files').tap();
  await b('New folder').tap();
  await save('Marketing');
  await b('Actions for Brochure').tap();
  await b('Move to').tap();
  await b('Marketing').tap();
  await expect(b('Open Brochure')).not.toBeVisible();
  await b('Open folder Marketing').tap();
  await b('Open Brochure').tap();
  await b('Pages').tap();
  await expect(b('Page 2')).toBeVisible();
  await b('Back to library').tap();
  await b('Actions for Brochure').tap();
  await b('Archive Brochure').tap();
  await expect(b('Open Brochure')).not.toBeVisible();
  await b('Archive').tap();
  await b('Actions for Brochure').tap();
  await b('Restore').tap();
  await expect(b('Open Brochure')).not.toBeVisible();
  await b('Recent').tap();
  await expect(b('Open Brochure')).toBeVisible();
});

test('image paste across canvases retains the asset after reopening', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  const create = async (title: string) => {
    await button('New canvas').tap();
    await screen.getByRole('textbox', 'Name').fill(title);
    await button('Save').tap();
    await expect(button('Back to library')).toBeVisible();
  };
  await create('Source');
  // A one-pixel PNG on the real macOS pasteboard.
  const png = '89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c020000000b4944415478da6364f80f00010501012718e3660000000049454e44ae426082';
  execFileSync('osascript', ['-e', `set the clipboard to «data PNGf${png}»`]);
  await desktop.keyboard.press('ControlOrMeta+v');
  await button('Frame 1').first().tap();
  await desktop.keyboard.press('ControlOrMeta+c');
  await button('Back to library').tap();
  await create('Destination');
  await desktop.keyboard.press('ControlOrMeta+v');
  await expect(button('Frame 1 copy').first()).toBeVisible();
  await button('Back to library').tap();
  await button('Open Destination').tap();
  await expect(button('Frame 1 copy').first()).toBeVisible();
  const library = home + '/userdata/design-canvases/library';
  const works = readdirSync(library).filter(name => name.endsWith('.json'))
    .map(name => JSON.parse(readFileSync(library + '/' + name, 'utf8')));
  const source = works.find(work => work.title === 'Source');
  const destination = works.find(work => work.title === 'Destination');
  expect(destination.assets[0].sha256).toBe(source.assets[0].sha256);
  const nodes = destination.pages[0].frames[0].layers.nodes;
  expect(nodes.find(node => node.tag === 'img').attributes.src).toBe('synara-asset:' + destination.assets[0].id);
});
