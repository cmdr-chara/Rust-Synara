import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { basename } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { test } from '@e2e-dev/desktop';
import { expect } from 'e2e';
import { killOrphanBackends, openFromMore, waitRail } from './helpers';

const runtime = fileURLToPath(new URL('../.runtime/', import.meta.url));
const launch = runtime + 'library-launch';
let home: string;

function requestLaunch() {
  writeFileSync(launch, process.pid + ' ' + basename(home) + '\n');
}

test.beforeEach(async ({ app, screen, desktop }) => {
  killOrphanBackends();
  home = mkdtempSync(runtime + 'home/library-');
  mkdirSync(home + '/bin');
  writeFileSync(home + '/bin/gh', readFileSync(new URL('../scripts/local-gh.py', import.meta.url)), { mode: 0o755 });
  mkdirSync(home + '/samples');
  execFileSync('git', ['init', '-q', home + '/samples']);
  writeFileSync(home + '/samples/example.ts', 'const answer = 42;\nconsole.log(answer);\n');
  writeFileSync(home + '/samples/more.ts', 'export const another = 1;\n');
  writeFileSync(home + '/onboarding-seen', '');
  writeFileSync(home + '/tour-seen', '');
  requestLaunch();
  await app.open();
  await waitRail(screen);
  // The shell can paint its rail before the managed backend has migrated SQLite.
  const deadline = Date.now() + 30000;
  while (true) {
    const database = home + '/userdata/state.sqlite';
    if (!existsSync(database)) {
      if (Date.now() > deadline) throw new Error('Managed backend did not create the isolated database');
      await delay(100);
      continue;
    }
    const tables = execFileSync('sqlite3', ['-readonly', database, '.timeout 1000',
      "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('projection_spaces','checkpoint_diff_blobs','projection_threads')"],
      { encoding: 'utf8' });
    if (tables.trim() === '3') break;
    if (Date.now() > deadline) throw new Error('Isolated workspace failed to initialize');
    await delay(100);
  }
  await desktop.closeApp();
  killOrphanBackends();
  // Populate only the fresh, offline test database after the normal migrations.
  execFileSync('sqlite3', [home + '/userdata/state.sqlite'], { input: `
    BEGIN;
    INSERT INTO projection_spaces VALUES ('work','Workspace','folder',0,datetime('now'),datetime('now'),NULL);
    INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at,space_id)
      VALUES ('p','Samples','${home.replaceAll("'", "''")}/samples','[]',datetime('now'),datetime('now'),'work');
    INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at) VALUES
      ('first','p','First draft','2025-11-01T00:00:00Z','2025-11-02T00:00:00Z'),
      ('second','p','Second draft','2025-11-01T00:00:00Z','2025-11-01T00:00:00Z');
    UPDATE projection_threads SET model_selection_json='{"provider":"codex","instanceId":"codex","model":"gpt-5.3-codex"}',
      runtime_mode='approval-required' WHERE thread_id='first';
    INSERT INTO projection_turns (thread_id,turn_id,state,requested_at,completed_at,checkpoint_files_json)
      VALUES ('first','turn1','completed','2025-11-02T00:00:00Z','2025-11-02T00:00:20Z','[]');
    UPDATE projection_turns SET checkpoint_turn_count=1,checkpoint_status='ready',checkpoint_ref='demo' WHERE thread_id='first';
    INSERT INTO checkpoint_diff_blobs VALUES ('first',0,1,'diff --git a/demo b/demo
@@ -1 +1 @@
-before
+snapshot',datetime('now'));
    INSERT INTO projection_thread_messages (message_id,thread_id,turn_id,role,text,is_streaming,created_at,updated_at) VALUES
      ('m1','first','turn1','user','Caffè [42] e caffè',0,'2025-11-02T00:00:00Z',datetime('now')),
      ('m2','first','turn1','assistant','Caffè trovato',0,'2025-11-02T00:00:20Z',datetime('now'));
    COMMIT;
  ` });
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await openFromMore(screen, 'Spaces');
  await screen.getByRole('button', 'Switch to Workspace').tap();
  await expect(screen.getByRole('button','Toggle Samples')).toBeVisible();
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

test('Usage rings follow the selected account and window across restarts', async ({ desktop, app, screen }) => {
  await desktop.closeApp();
  killOrphanBackends();
  mkdirSync(home + '/provider-usage', { recursive: true });
  writeFileSync(home + '/provider-usage/codex.json', JSON.stringify({
    capturedAt: new Date().toISOString(),
    payload: { rateLimits: { primary: { usedPercent: 15 }, secondary: { usedPercent: 63 } } },
  }));
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const button = (name: string) => screen.getByRole('button', name);
  await button('Open usage settings for Codex, Weekly 37% remaining, 5h 85% remaining').tap();
  await button('Sidebar usage rings: Weekly').tap();
  const prefs = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  await expect.poll(() => prefs().railUsageWindow).toBe('weekly');
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('Open usage settings for Codex, Weekly 37% remaining').tap();
  await screen.getByRole('switch', 'Show usage for Codex').tap();
  await expect.poll(() => prefs().railUsageInstanceIds).toEqual(['claudeAgent']);
  await expect(button('Open usage settings for Codex, Weekly 37% remaining')).not.toBeVisible();
});

test('Usage separates two Codex accounts and limits the rail to four enabled accounts', async ({ desktop, app, screen }) => {
  await desktop.closeApp();
  killOrphanBackends();
  const accounts = ['work', 'personal', 'other', 'extra'].map(id => ({ id, label: id }));
  const settings = { providers: { codex: { accounts } } };
  writeFileSync(home + '/userdata/settings.json', JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
  mkdirSync(home + '/provider-usage', { recursive: true });
  for (const [instanceId, usedPercent] of [['codex', 80], ['codex_work', 21]] as const) {
    const suffix = instanceId === 'codex' ? '' : '-' + createHash('sha256').update(instanceId).digest('hex');
    writeFileSync(home + '/provider-usage/codex' + suffix + '.json', JSON.stringify({
      provider: 'codex', instanceId, capturedAt: new Date().toISOString(),
      payload: { rateLimits: { primary: { usedPercent } } },
    }));
  }
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const main = screen.getByRole('button', 'Open usage settings for Codex · Default, 5h 20% remaining');
  await main.tap();
  const toggle = (label: string) => screen.getByRole('switch', 'Show usage for Codex · ' + label);
  await toggle('work').tap();
  await expect(screen.getByRole('button', 'Open usage settings for Codex · work, 5h 79% remaining')).toBeVisible();
  await expect(main).toBeVisible();
  await toggle('personal').tap();
  await expect(toggle('extra')).toBeDisabled();
  await toggle('work').tap();
  await toggle('extra').tap();
  const prefs = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  await expect.poll(() => prefs().railUsageInstanceIds).toEqual(['codex', 'claudeAgent', 'codex_personal', 'codex_extra']);
});

function installReviewSkills() {
  for (const folder of ['skills', '.claude/skills']) {
    const dir = home + '/' + folder + '/review-examples';
    mkdirSync(dir, { recursive: true });
    writeFileSync(dir + '/SKILL.md', '---\nname: review-examples\ndescription: Review sample files.\n---\nCheck examples.');
  }
}

test('Skills shares one preference across portable and provider copies after restart', async ({ desktop, app, screen }) => {
  installReviewSkills();
  const openSkills = async () => {
    await screen.getByRole('button', 'Help').tap();
    await screen.getByRole('button', 'Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-skills').tap();
    await screen.getByText('Shared skills').waitFor();
  };
  const disabled = () => JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.skills.disabled;
  await openSkills();
  await screen.getByRole('switch', 'Enable the review-examples skill').tap();
  await expect.poll(disabled).toEqual(['review-examples']);
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await openSkills();
  await screen.getByText('0 of 1 enabled').waitFor();
  await screen.getByRole('switch', 'Enable the review-examples skill').tap();
  await expect.poll(disabled).toEqual([]);
  await expect(screen.getByText('1 of 1 enabled')).toBeVisible();
});

function configureMateProvider() {
  const binaryPath = fileURLToPath(new URL('../scripts/local-codex.py', import.meta.url));
  const settings = { providers: { codex: { enabled: true, binaryPath } } };
  writeFileSync(home + '/userdata/settings.json', JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
}

test('Mates retries billing and unlocks the roster only after an Alto grant', async ({ desktop, app, screen }) => {
  await desktop.closeApp();
  killOrphanBackends();
  configureMateProvider();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const button = (name: string) => screen.getByRole('button', name);
  let status = { available: true, access: 'none', validUntil: null };
  const server = createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/v1/billing/status') res.end(JSON.stringify(status));
    else if (req.url === '/api/v1/me') res.end(JSON.stringify({ id: 'fixture', organization: { id: 'test' } }));
    else res.writeHead(404).end('{}');
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing local account port');
    await button('Mates').tap();
    await button('Sign in').waitFor();
    const accountUrl = 'http://127.0.0.1:' + address.port;
    writeFileSync(home + '/account-credentials.json', JSON.stringify({
      accountUrl, workosApiUrl: accountUrl, workosClientId: 'fixture', organizationId: 'test',
      accessToken: 'fixture', refreshToken: 'fixture', userId: 'fixture',
      hostId: 'fixture', deviceId: 'fixture', hostKeyGeneration: 1,
    }));
    await button('Check again').tap();
    await button('View plans').waitFor();
    status.available = false;
    await button('Check again').tap();
    await button('Reload mates').waitFor();
    status = { available: true, access: 'granted', validUntil: null };
    await button('Reload mates').tap();
    await button('Not now').tap();
    await expect(button('Chat with SynMate')).toBeVisible();
    rmSync(home + '/account-credentials.json');
    await expect(button('Sign in')).toBeVisible();
    await expect(button('Chat with SynMate')).not.toBeVisible();
  } finally {
    await new Promise<void>(resolve => server.close(() => resolve()));
  }
});

test('Mates manages the roster and keeps a separate conversation and draft per mate', async ({ desktop, app, screen }) => {
  await desktop.closeApp();
  killOrphanBackends();
  writeFileSync(home + '/mates-enabled', '');
  installReviewSkills();
  configureMateProvider();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const button = (name: string) => screen.getByRole('button', name);
  const field = (name: string) => screen.getByRole('textbox', name);
  const input = field('Mate message');
  await button('Mates').tap();
  await button('Not now').tap();
  await expect(button('Chat with SynMate')).toBeVisible();
  await input.fill('Keep this for SynMate');
  await button('New mate').tap();
  await button('Use QA template').tap();
  await expect(field('Role')).toHaveValue('Tests and reviews');
  await field('Mate name').fill('Nova');
  await field('Role').fill('Reviewer');
  await field('Instructions').fill('Review the examples.');
  await button('Choose star').tap();
  await button('Advanced').tap();
  await button('Task model').tap();
  await button('model GPT-5.3 Codex').tap();
  await button('All projects').tap();
  await button('Include Samples').tap();
  await field('Paths').fill('src');
  await button('Pin review-examples').tap();
  await button('Create mate').tap();
  await expect(button('Chat with Nova')).toBeVisible();
  await expect(input).toHaveValue('');
  await button('Pin mate').tap();
  await expect(button('Unpin mate')).toBeVisible();
  await input.fill('Quick chat test');
  await button('Send message').tap();
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  await button('Chat with SynMate').tap();
  await expect(input).toHaveValue('Keep this for SynMate');
  await button('Chat with Nova').tap();
  await expect(input).toHaveValue('');
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  await button('Edit mate').tap();
  await expect(field('Role')).toHaveValue('Reviewer');
  await button('Advanced').tap();
  await expect(button('Same as mate')).toBeVisible();
  await expect(button('Exclude Samples')).toBeVisible();
  await expect(field('Paths')).toHaveValue('src');
  await expect(button('Unpin review-examples')).toBeVisible();
  await button('General').tap();
  await field('Mate name').fill('Luna');
  await button('Save mate').tap();
  await expect(button('Chat with Luna')).toBeVisible();
  const database = home + '/userdata/state.sqlite';
  const query = (sql: string) =>
    execFileSync('sqlite3', [database, '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  expect(query("SELECT json_extract(pinned_skills_json, '$[0].path') FROM bot_profiles WHERE kind!='main'"))
    .toBe(home + '/skills/review-examples/SKILL.md');
  query(`
    INSERT INTO bot_delegations (
      delegation_id,request_id,root_id,depth,chain_json,from_project_id,from_thread_id,
      to_project_id,to_thread_id,message_id,brief,source_messages_json,human_rooted,
      state,task_ids_json,created_at,updated_at
    )
    SELECT 'review','request','review',1,'[]',a.project_id,a.coordinator_thread_id,
      b.project_id,b.coordinator_thread_id,'review-msg','Check the changes','[]',1,
      'awaiting-start','[]',datetime('now'),datetime('now')
    FROM project_agent_configs a JOIN project_agent_configs b
    WHERE a.coordinator_name = 'SynMate' AND b.coordinator_name = 'Luna';
    INSERT INTO project_agent_work_items
      (work_item_id,project_id,scope_key,task_index,state,revision,record_json)
    SELECT 'work',project_id,'sample',1,'queued',1,'{"title":"Review examples"}'
    FROM project_agent_configs WHERE coordinator_name = 'Luna';
  `);
  await expect(button('Start')).toBeVisible();
  await button('Not now').tap();
  await expect.poll(() => query("SELECT state FROM bot_delegations WHERE delegation_id='review'")).toBe('cancelled');
  await expect(button('Start')).not.toBeVisible();
  query(`
    INSERT INTO bot_delegations (
      delegation_id,request_id,root_id,depth,chain_json,from_project_id,from_thread_id,
      to_project_id,to_thread_id,message_id,brief,source_messages_json,human_rooted,
      state,task_ids_json,created_at,updated_at
    )
    SELECT 'another','another','another',1,'[]',from_project_id,from_thread_id,
      to_project_id,to_thread_id,'another-msg','Review another example','[]',1,
      'awaiting-start','[]',datetime('now'),datetime('now')
    FROM bot_delegations WHERE delegation_id='review';
  `);
  await button('Start').tap();
  await expect.poll(() => query("SELECT count(*) FROM projection_thread_messages WHERE message_id='another-msg' AND text LIKE '%Review another example%'")).toBe('1');
  await button('Activity').tap();
  await expect(button('Review examples')).toBeVisible();
  await button('Stop Review examples').tap();
  await expect.poll(() => query("SELECT state FROM project_agent_work_items WHERE work_item_id='work'")).toBe('cancelled');
  await button('Home').tap();
  await button('Mates').tap();
  await expect(button('Unpin mate')).toBeVisible();
  await button('Edit mate').tap();
  await button('Remove mate').tap();
  await button('Confirm removal').tap();
  await expect(button('Chat with Luna')).not.toBeVisible();
  await expect(input).toHaveValue('Keep this for SynMate');
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await screen.getByTestId('settings-nav-synbot').tap();
  await button('Per task').tap();
  const setting = (key: string) => query(`SELECT json_extract(settings_json,'$.${key}') FROM bot_settings`);
  await expect.poll(() => setting('recapMode')).toBe('task');
  await button('4').tap();
  await expect.poll(() => setting('maxParallelTasks')).toBe('4');
  await screen.getByRole('switch', 'Require merge proof').tap();
  await expect.poll(() => setting('mergeProofEnabled')).toBe('1');
  await button('Per request').tap();
  await expect.poll(() => setting('recapMode')).toBe('request');
  await button('3').tap();
  await expect.poll(() => setting('maxParallelTasks')).toBe('3');
  await screen.getByRole('switch', 'Require merge proof').tap();
  await expect.poll(() => setting('mergeProofEnabled')).toBe('0');
});

test('rename sets an exact title or generates one without starting a turn', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  const input = screen.getByRole('textbox', 'Message composer');
  await input.fill('/rename Manual title');
  await desktop.keyboard.press('Enter');
  await expect(button('Manual title')).toBeVisible();
  await input.fill('/rename ');
  await desktop.keyboard.press('Enter');
  await expect(button('Search coffee examples')).toBeVisible();
  const count = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'"], { encoding: 'utf8' });
  expect(count.trim()).toBe('2');
});

test('Profile loads local activity and Accounts opens provider management', async ({ screen }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await button('Profile').tap();
  await expect(screen.getByText('Total prompts')).toBeVisible();
  await expect(screen.getByText('1 day')).toBeVisible();
  await expect(screen.getByText('Activity · prompts')).toBeVisible();
  await button('Accounts').tap();
  await expect(screen.getByText('Manage agents')).toBeVisible();
  await button('Providers').last().tap();
  await expect(screen.getByText('Coding agents.')).toBeVisible();
});

test('Git writing model and attribution persist across launches and reset independently', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const open = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await button('Models').tap();
  };
  const settings = () => JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings;
  const attribution = screen.getByRole('switch', 'Add Synara attribution');
  const reset = button('Reset Git writing model to default');
  await open();
  await button('Git text generation model').tap();
  await button('Codex / GPT-5.3 Codex').tap();
  await expect(reset).toBeVisible();
  await attribution.tap();
  await expect.poll(() => settings().gitAttributionEnabled).toBe(false);
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await open();
  await expect(reset).toBeVisible();
  expect(settings().textGenerationModelSelection.model).toBe('gpt-5.3-codex');
  await reset.tap();
  await expect(reset).not.toBeVisible();
  expect(settings().textGenerationModelSelection.model).toBe('gpt-6-luna');
  expect(settings().gitAttributionEnabled).toBe(false);
  await attribution.tap();
  await expect.poll(() => settings().gitAttributionEnabled).toBe(true);
});

test('Git writing instructions survive style changes and reset with the row', async ({ screen }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const input = screen.getByRole('textbox', 'Custom source control writing instructions');
  const change = async (style: string) => {
    await button('Source control writing style').tap();
    await button(style).tap();
  };
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await button('Models').tap();
  await change('Custom instructions');
  await input.fill('Keep titles short');
  await change('Conventional Commits');
  await expect(input).not.toBeVisible();
  await change('Custom instructions');
  await expect(input).toHaveValue('Keep titles short');
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.sourceControlCustomInstructions).toBe('Keep titles short');
  const reset = button('Reset Source control writing style to default');
  await reset.tap();
  await expect(reset).not.toBeVisible();
  await expect(screen.getByText('Repository conventions')).toBeVisible();
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.sourceControlCustomInstructions).toBe('');
});

test('chat preferences persist and Enter steers a live turn', async ({ app, screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const settings = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await button('Chats').tap();
  };
  await settings();
  await button('Follow-up behavior: Steer').tap();
  await button('Max title words').tap();
  await button('8 words').tap();
  await expect(button('Reset Max title words to default')).toBeVisible();
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.threadTitleMaxWords).toBe(8);
  await button('Side chat expiry: 24 hours').tap();
  await expect(button('Reset Side chat expiry to default')).toBeVisible();
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.sidechatExpiry).toBe('24h');
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await settings();
  await expect(button('Reset Follow-up behavior to default')).toBeVisible();
  await expect(screen.getByText('8 words')).toBeVisible();
  await button('Reset Max title words to default').tap();
  await expect(button('Reset Max title words to default')).not.toBeVisible();
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.threadTitleMaxWords).toBe(6);
  await button('Reset Side chat expiry to default').tap();
  await expect(button('Reset Side chat expiry to default')).not.toBeVisible();
  expect(JSON.parse(readFileSync(home + '/userdata/settings.json', 'utf8')).settings.sidechatExpiry).toBe('1h');
  await button('Close settings').tap();
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  const input = screen.getByRole('textbox', 'Message composer');
  await input.fill('Wait for steering');
  await button('Send message').tap();
  await expect(screen.getByText('Ready for steering')).toBeVisible();
  await input.fill('Blue');
  await desktop.keyboard.press('Enter');
  await expect(screen.getByText('Steered to Blue')).toBeVisible();
});

test('sidebar order is shared with Layout and survives restart', async ({ app, screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const layout = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await button('Layout').tap();
  };
  await button('Sort projects').tap();
  await button('Recently added').tap();
  await layout();
  await expect(button('Reset Project order to default')).toBeVisible();
  await button('Thread order').tap();
  await button('Newest first').tap();
  await expect(button('Reset Thread order to default')).toBeVisible();
  const preferences = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  expect(preferences().sidebarThreadSortOrder).toBe('created_at');
  expect(preferences().sidebarProjectSortOrder).toBe('created_at');
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await layout();
  await expect(screen.getByText('Recently added')).toBeVisible();
  await expect(screen.getByText('Newest first')).toBeVisible();
  await button('Reset Thread order to default').tap();
  await button('Reset Project order to default').tap();
  await expect(button('Reset Project order to default')).not.toBeVisible();
  expect(preferences().sidebarThreadSortOrder).toBe('updated_at');
  expect(preferences().sidebarProjectSortOrder).toBe('manual');
});

test('archive and delete confirmation settings apply to thread actions', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await screen.getByRole('textbox', 'Search settings').fill('Confirm thread archive');
  await button('Confirm thread archive').tap();
  await screen.getByRole('switch', 'Confirm thread archive').tap();
  await screen.getByRole('switch', 'Confirm thread deletion').tap();
  await button('Close settings').tap();
  await button('First draft').tap();
  await desktop.keyboard.press('ControlOrMeta+Alt+Shift+a');
  await expect(screen.getByText('Archive thread?')).toBeVisible();
  await button('Cancel').tap();
  await button('Actions for Second draft').tap();
  await button('Delete').tap();
  await expect(button('Second draft')).not.toBeVisible();
  await expect(button('First draft')).toBeVisible();
  const result = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT thread_id FROM projection_threads WHERE archived_at IS NULL AND deleted_at IS NULL"], { encoding: 'utf8' });
  expect(result.trim()).toBe('first');
});

test('message pins survive restart and forks stop at the selected answer', async ({ app, screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const db = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  await button('First draft').tap();
  await button('Pin message').tap();
  await expect(button('Unpin message')).toBeVisible();
  await button('Toggle environment panel').tap();
  await button('Mark as done').tap();
  await expect(button('Mark as incomplete')).toBeVisible();
  const label = screen.getByRole('textbox', 'Pinned message label');
  await button('Rename pinned message').tap();
  await label.fill('  Rivedere domani  ');
  await desktop.keyboard.press('Enter');
  await expect(button('Jump to Rivedere domani')).toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  db(`INSERT INTO projection_thread_messages (message_id,thread_id,role,text,is_streaming,created_at,updated_at)
      VALUES ('later','first','user','Outside the fork',0,'2025-11-03T00:00:00Z',datetime('now'))`);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('First draft').tap();
  await expect(screen.getByText('Outside the fork')).toBeVisible();
  await button('Toggle environment panel').tap();
  await expect(button('Mark as incomplete')).toBeVisible();
  await expect(button('Jump to Rivedere domani')).toBeVisible();
  await button('Rename pinned message').tap();
  await label.fill('Annullato');
  await desktop.keyboard.press('Escape');
  await expect(button('Jump to Rivedere domani')).toBeVisible();
  await button('Rename pinned message').tap();
  await label.fill('   ');
  await desktop.keyboard.press('Enter');
  await button('Jump to Caffè trovato').tap();
  await expect(button('Rename pinned message')).not.toBeVisible();
  await button('Unpin message').tap();
  await expect(button('Pin message')).toBeVisible();
  await button('Fork from message').tap();
  await expect(button('Active tab: First draft (2)')).toBeVisible();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await expect(screen.getByText('Outside the fork')).not.toBeVisible();
  expect(db(`SELECT fork_source_message_id, count(m.message_id)
      FROM projection_threads t JOIN projection_thread_messages m USING(thread_id)
      WHERE t.fork_source_thread_id='first' GROUP BY t.thread_id`)).toBe('m2|2');
  expect(db("SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'")).toBe('3');
});

test('Tab accepts a composer prediction as an editable draft in its own thread', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const input = screen.getByRole('textbox', 'Message composer');
  const suggestion = button('Accept suggestion: Run the checks');
  await button('First draft').tap();
  await screen.getByText('Caffè trovato').waitFor();
  await input.fill('Quick chat test');
  await button('Send message').tap();
  await screen.getByText('Quick chat reply').waitFor();
  await expect(suggestion).toBeVisible();
  await expect(input).toHaveValue('');
  await button('Second draft').tap();
  await expect(suggestion).not.toBeVisible();
  await button('First draft').tap();
  await suggestion.waitFor();
  // macOS reports AXFocused only in the foreground window.
  execFileSync('osascript', ['-e', 'tell application "System Events" to set frontmost of first application process whose bundle identifier is "dev.synara.shell-e2e" to true']);
  await input.tap();
  await desktop.keyboard.press('x');
  await expect(input).toHaveValue('x');
  await desktop.keyboard.press('ControlOrMeta+l');
  await desktop.keyboard.press('y');
  await expect(input).toHaveValue('x');
  await expect(suggestion).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+l');
  await desktop.keyboard.press('Backspace');
  await suggestion.waitFor();
  await desktop.keyboard.press('Tab');
  await expect(input).toHaveValue('Run the checks');
  await expect(suggestion).not.toBeVisible();
  await expect(button('Send message')).toBeVisible();
  await button('Second draft').tap();
  await expect(input).toHaveValue('');
  await button('First draft').tap();
  await expect(input).toHaveValue('Run the checks');
});

test('Command Enter overrides queue for a single turn', async ({ screen, desktop }) => {
  await screen.getByRole('button', 'First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  const input = screen.getByRole('textbox', 'Message composer');
  await input.fill('Wait for steering');
  await screen.getByRole('button', 'Send message').tap();
  await expect(screen.getByText('Ready for steering')).toBeVisible();
  await input.fill('Green');
  await desktop.keyboard.press('ControlOrMeta+Enter');
  await expect(screen.getByText('Steered to Green')).toBeVisible();
});

test('save chord toggles the sidebar outside the editor', async ({ screen, desktop }) => {
  const samples = screen.getByRole('button', 'Toggle Samples');
  await desktop.keyboard.press('ControlOrMeta+s');
  await expect(samples).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+s');
  await expect(samples).toBeVisible();
});

test('terminal shortcuts distinguish the workspace, chat and right dock', async ({ screen, desktop }) => {
  const add = screen.getByRole('button', 'New terminal');
  const chat = screen.getByText('Caffè trovato');
  await expect(chat).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+j');
  await expect(add).toBeVisible();
  await desktop.keyboard.press('Control+2');
  await expect(add).not.toBeVisible();
  await expect(chat).toBeVisible();
  await desktop.keyboard.press('Control+1');
  await expect(add).toBeVisible();
  await add.tap();
  const second = screen.getByRole('button', 'Terminal 2');
  await expect(second).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+w');
  await expect(second).not.toBeVisible();
  await expect(add).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+j');
  await expect(add).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+j');
  const terminal = screen.getByRole('group', 'Terminal');
  await expect(terminal).toBeVisible();
  await expect(chat).toBeVisible();
  await expect(add).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+j');
  await expect(terminal).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Shift+j');
  await expect(add).toBeVisible();
  await expect(terminal).toBeVisible();
  await expect(screen.getByRole('button', 'Chat')).not.toBeVisible();
});

test('thread tabs isolate composer drafts and persist access and plan modes', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const input = screen.getByRole('textbox', 'Message composer');
  await button('First draft').tap();
  await expect(screen.getByText('Approval required')).toBeVisible();
  await input.fill('Only for the first chat');
  await button('Second draft').tap();
  await expect(input).toHaveValue('');
  await expect(screen.getByText('Full access')).toBeVisible();
  await button('Runtime mode').tap();
  await button('Approval required').tap();
  await expect(screen.getByText('Approval required')).toBeVisible();
  await button('Runtime mode').tap();
  await button('Full access').tap();
  await expect(screen.getByText('Full access')).toBeVisible();
  await input.fill('Only for the second chat');
  await button('First draft').tap();
  await expect(input).toHaveValue('Only for the first chat');
  await expect(screen.getByText('Approval required')).toBeVisible();
  await button('Add attachment').tap();
  await button('Plan mode').tap();
  await button('Second draft').tap();
  await expect(input).toHaveValue('Only for the second chat');
  await expect(screen.getByText('Full access')).toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  const modes = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT thread_id,runtime_mode,interaction_mode FROM projection_threads WHERE thread_id IN ('first','second') ORDER BY thread_id"],
    { encoding: 'utf8' });
  expect(modes.trim()).toBe('first|approval-required|plan\nsecond|full-access|default');
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await expect(button('Active tab: Second draft')).toBeVisible();
  await expect(screen.getByText('Full access')).toBeVisible();
  await button('First draft').tap();
  await expect(screen.getByText('Approval required')).toBeVisible();
});

test('numbered tab shortcuts and the preferred editor use the active workspace', async ({ screen, desktop, app }) => {
  await desktop.closeApp();
  killOrphanBackends();
  writeFileSync(home + '/bin/code', '#!/bin/sh\nprintf "%s\\n" "$@" > "$SYNARA_HOME/editor-target"\n', { mode: 0o755 });
  writeFileSync(home + '/last-editor', 'vscode');
  writeFileSync(home + '/userdata/keybindings.json', JSON.stringify([
    { key: 'mod+ctrl+1', command: 'threadTab.jump.1' },
    { key: 'mod+ctrl+2', command: 'threadTab.jump.2' },
  ]));
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const b = (name: string) => screen.getByRole('button', name);
  await expect(b('Active tab: First draft')).toBeVisible();
  await b('Second draft').tap();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Control+1');
  await expect(b('Active tab: First draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Control+2');
  await expect(b('Active tab: Second draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+o');
  const deadline = Date.now() + 5000;
  while (!existsSync(home + '/editor-target') && Date.now() < deadline) await delay(50);
  expect(readFileSync(home + '/editor-target', 'utf8').trim()).toBe(home + '/samples');
});

test('quick chat opens a separate draft and Escape closes it', async ({ screen, desktop }) => {
  const input = screen.getByRole('textbox', 'Quick chat message');
  const window = await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  expect(await window.title()).toBe('Quick chat');
  await expect(input).toBeVisible();
  await input.fill('A separate draft');
  await desktop.keyboard.press('Escape');
  await expect(input).not.toBeVisible();
  await expect(screen.getByRole('button', 'Toggle Samples')).toBeVisible();
  await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  await expect(input).toHaveValue('A separate draft');
  await desktop.keyboard.press('Escape');
  await expect(input).not.toBeVisible();
});

test('pop out a saved thread and continue in the same account without replacing the quick draft', async ({ screen, desktop }) => {
  const input = screen.getByRole('textbox', 'Quick chat message');
  await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  await input.fill('Keep this draft');
  await desktop.keyboard.press('Escape');
  await expect(input).not.toBeVisible();
  await screen.getByRole('button', 'Second draft').tap();
  await expect(screen.getByRole('button', 'Active tab: Second draft')).toBeVisible();
  await screen.getByRole('button', 'Actions for First draft').tap();
  const pop = screen.getByRole('button', 'Pop Out in New Window');
  await expect(pop).toBeVisible();
  await desktop.waitForWindow(() => pop.tap());
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await expect(input).toHaveValue('');
  await input.fill('Quick chat test');
  await screen.getByRole('button', 'Send quick chat').tap();
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  await screen.getByRole('button', 'Open in Synara').tap();
  await expect(screen.getByRole('button', 'Active tab: First draft')).toBeVisible();
  await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  await expect(input).toHaveValue('Keep this draft');
  await desktop.keyboard.press('Escape');
  await desktop.closeApp();
  killOrphanBackends();
  const result = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT thread_id,runtime_mode,json_extract(model_selection_json,'$.instanceId') FROM projection_threads JOIN projection_thread_messages USING(thread_id) WHERE text='Quick chat test'"], { encoding: 'utf8' });
  expect(result.trim()).toBe('first|approval-required|codex');
});

function island(action: 'read' | 'fill' | 'press' | 'terminate', target: string) {
  execFileSync(runtime + 'island-ax', [action, target], { stdio: 'inherit' });
}

test('dock a conversation in the island, reply there and pop out the same thread', async ({ screen, desktop }) => {
  await screen.getByRole('button', 'Second draft').tap();
  await expect(screen.getByRole('button', 'Active tab: Second draft')).toBeVisible();
  await screen.getByRole('button', 'Actions for First draft').tap();
  await desktop.waitForWindow(() => screen.getByRole('button', 'Pop Out in New Window').tap());
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await screen.getByRole('button', 'Dock in notch').tap();
  await expect(screen.getByRole('textbox', 'Quick chat message')).not.toBeVisible();
  island('read', 'Caffè trovato');
  island('fill', 'Quick chat test');
  island('press', 'Send');
  island('read', 'Quick chat reply');
  await desktop.waitForWindow(async () => island('press', 'Pop out'));
  await expect(screen.getByText('Quick chat reply')).toBeVisible();
  await screen.getByRole('button', 'Open in Synara').tap();
  await expect(screen.getByRole('button', 'Active tab: First draft')).toBeVisible();
});

test('island stops a turn and approves the next one on the same thread', async ({ screen, desktop }) => {
  await screen.getByRole('button', 'Actions for First draft').tap();
  await desktop.waitForWindow(() => screen.getByRole('button', 'Pop Out in New Window').tap());
  await screen.getByRole('button', 'Dock in notch').tap();
  island('read', 'Caffè trovato');
  island('fill', 'Hold quick turn');
  island('press', 'Send');
  island('press', 'Stop');
  island('read', 'Send');
  island('fill', 'Request island approval');
  island('press', 'Send');
  island('read', 'echo example');
  island('press', 'Allow');
  island('read', 'Answers confirmed');
  island('press', 'Open Synara');
  await expect(screen.getByText('Answers confirmed').first()).toBeVisible();
  const turns = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT state FROM projection_turns WHERE thread_id='first' AND turn_id!='turn1' ORDER BY requested_at"], { encoding: 'utf8' });
  expect(turns.trim()).toBe('interrupted\ncompleted');
});

test('the island preference survives restart and starts the panel again', async ({ app, screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  const settings = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await button('Notifications').tap();
  };
  const toggle = screen.getByRole('switch', 'Notch island');
  await settings();
  await expect(toggle).toBeChecked();
  await toggle.tap();
  await expect(toggle).not.toBeChecked();
  const enabled = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8')).notchIslandEnabled;
  expect(enabled()).toBe(false);
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await settings();
  await expect(toggle).not.toBeChecked();
  await toggle.tap();
  await expect(toggle).toBeChecked();
  expect(enabled()).toBe(true);
  await button('Close settings').tap();
  await button('Actions for First draft').tap();
  await desktop.waitForWindow(() => button('Pop Out in New Window').tap());
  await button('Dock in notch').tap();
  island('read', 'Caffè trovato');
});

test('a replacement island queues a reply behind an approval', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await button('Actions for First draft').tap();
  await desktop.waitForWindow(() => button('Pop Out in New Window').tap());
  await expect(button('Dock in notch')).toBeVisible();
  island('terminate', '');
  await expect(button('Dock in notch')).not.toBeVisible();
  await button('Dock in notch').tap();
  island('read', 'Caffè trovato');
  island('fill', 'Request island approval');
  island('press', 'Send');
  island('read', 'echo example');
  island('fill', 'Quick chat test');
  island('press', 'Send');
  island('read', 'Quick chat test');
  island('press', 'Allow');
  island('read', 'Answers confirmed');
  island('read', 'Quick chat reply');
  const turns = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT state FROM projection_turns WHERE thread_id='first' AND turn_id!='turn1' ORDER BY requested_at"], { encoding: 'utf8' });
  expect(turns.trim()).toBe('completed\ncompleted');
});

test('thread copy menu writes the workspace path and thread ID', async ({ screen }) => {
  for (const [action, value] of [['Path', home + '/samples'], ['Thread ID', 'second']]) {
    await screen.getByRole('button', 'Actions for Second draft').tap();
    await screen.getByRole('button', 'Copy').tap();
    await screen.getByRole('menuitem', action).tap();
    await expect(screen.getByRole('button', 'Open Path in Terminal')).not.toBeVisible();
    expect(execFileSync('pbpaste', { encoding: 'utf8' })).toBe(value);
  }
});

test('thread actions open the selected workspace path in its terminal', async ({ screen }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await b('Actions for Second draft').tap();
  await b('Open Path in Terminal').tap();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await expect(b('New terminal')).toBeVisible();
  await expect(screen.getByRole('group', 'Terminal')).toBeVisible();
});

test('quick chat sends in the latest project and opens the reply in Synara', async ({ screen, desktop }) => {
  const window = await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  expect(await window.title()).toBe('Quick chat');
  await screen.getByRole('textbox', 'Quick chat message').fill('Quick chat test');
  await screen.getByRole('button', 'Send quick chat').tap();
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  await screen.getByRole('button', 'Open in Synara').tap();
  await expect(screen.getByRole('button', 'Toggle Samples')).toBeVisible();
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  const project = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT project_id FROM projection_threads JOIN projection_thread_messages USING(thread_id) WHERE text='Quick chat test'"], { encoding: 'utf8' });
  expect(project.trim()).toBe('p');
});

test('quick chat stops its own turn and accepts the next message', async ({ screen, desktop }) => {
  await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  const input = screen.getByRole('textbox', 'Quick chat message');
  const send = screen.getByRole('button', 'Send quick chat');
  await input.fill('Hold quick turn');
  await send.tap();
  const stop = screen.getByRole('button', 'Stop turn');
  await expect(stop).toBeVisible();
  await stop.tap();
  await expect(send).toBeVisible();
  await input.fill('Quick chat test');
  await send.tap();
  await expect(screen.getByText('Quick chat reply').first()).toBeVisible();
  const turns = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT state FROM projection_turns WHERE thread_id IN (SELECT thread_id FROM projection_thread_messages WHERE text='Hold quick turn') ORDER BY requested_at"], { encoding: 'utf8' });
  expect(turns.trim()).toBe('interrupted\ncompleted');
});

test('quick chat keeps provider questions in the compact conversation', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await desktop.waitForWindow(() => desktop.keyboard.press('ControlOrMeta+Shift+Space'));
  await button('Runtime mode').tap();
  await screen.getByRole('menuitem', 'Approval required').tap();
  await expect(screen.getByRole('menuitem', 'Approval required')).not.toBeVisible();
  await expect(screen.getByText('Approval required')).toBeVisible();
  await screen.getByRole('textbox', 'Quick chat message').fill('Choose a color');
  await button('Send quick chat').tap();
  await button('Blue').tap();
  await button('Next').tap();
  await screen.getByRole('textbox', 'Your answer').fill('Compact');
  await button('Submit').tap();
  await expect(screen.getByText('echo example').first()).toBeVisible();
  await button('Allow once').tap();
  await expect(screen.getByText('Answers confirmed').first()).toBeVisible();
});

test('import chat copies local histories once without binding the source session', async ({ screen, desktop }) => {
  const b = (name: string) => screen.getByRole('button', name);
  const cwd = home + '/samples';
  const claude = home + '/.claude/projects/samples';
  const codex = home + '/.codex/sessions';
  const id = 'b7248726-7ff3-4f25-95de-8e9b517954d0';
  mkdirSync(claude, { recursive: true });
  mkdirSync(codex, { recursive: true });
  const timestamp = '2026-01-01T00:00:00.000Z';
  const claudePath = claude + '/' + id + '.jsonl';
  const lines = [
    { type: 'summary', summary: 'Claude notes' },
    { type: 'user', cwd, timestamp, message: { content: 'Read the notes' } },
    { type: 'assistant', cwd, timestamp, message: { content: [{ type: 'text', text: 'Copied from Claude' }] } },
  ].map(row => JSON.stringify(row)).join('\n');
  writeFileSync(claudePath, lines);
  const rollout = codex + '/rollout-2026-' + id + '.jsonl';
  writeFileSync(rollout, [
    { type: 'session_meta', payload: { id, cwd } },
    { type: 'response_item', timestamp, payload: { type: 'message', role: 'user', content: [{ text: 'Review code' }] } },
    { type: 'response_item', timestamp, payload: { type: 'message', role: 'assistant', content: [{ text: 'Copied from Codex' }] } },
  ].map(row => JSON.stringify(row)).join('\n'));
  execFileSync('sqlite3', [home + '/.codex/state_5.sqlite'], { input: `
    CREATE TABLE threads(id TEXT, cwd TEXT, source TEXT, created_at INTEGER, updated_at INTEGER, title TEXT, rollout_path TEXT);
    INSERT INTO threads VALUES('${id}', '${cwd.replaceAll("'", "''")}', 'cli', 1767225600, 1767225601, 'Codex notes', '${rollout.replaceAll("'", "''")}');
  ` });
  for (const name of ['Claude', 'Codex']) {
    await desktop.keyboard.press('ControlOrMeta+i');
    await b(name + ' notes').tap();
    await b('Import chat').tap();
    await expect(screen.getByText('Copied from ' + name)).toBeVisible();
  }
  await desktop.keyboard.press('ControlOrMeta+i');
  await b('Open imported chat Claude notes').tap();
  await expect(screen.getByText('Copied from Claude')).toBeVisible();
  expect(readFileSync(claudePath, 'utf8')).toBe(lines);
  const query = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  expect(query("SELECT count(*) FROM project_import_origins WHERE project_id='p' AND status='completed'")).toBe('2');
  expect(query('SELECT count(*) FROM projection_thread_messages JOIN project_import_origins USING(thread_id)')).toBe('4');
  expect(query("SELECT m.created_at, count(*) FROM projection_thread_messages m JOIN project_import_origins USING(thread_id) GROUP BY m.created_at ORDER BY m.created_at")).toBe(
    '2026-01-01T00:00:00.000Z|2\n2026-01-01T00:00:00.001Z|2'
  );
  expect(query('SELECT count(*) FROM provider_session_runtime JOIN project_import_origins USING(thread_id)')).toBe('0');
});

test('resume Cursor only after the selected account accepts the session', async ({ screen, desktop, app }) => {
  await desktop.closeApp();
  killOrphanBackends();
  const binaryPath = fileURLToPath(new URL('../scripts/local-cursor.py', import.meta.url));
  const settings = { providers: { cursor: { enabled: true, binaryPath, customModels: ['fixture'] } } };
  writeFileSync(home + '/userdata/settings.json', JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const query = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  await expect(screen.getByRole('button', 'First draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+i');
  const cursor = screen.getByRole('button', 'Import from Cursor');
  await expect(cursor).toBeVisible();
  await cursor.tap();
  const input = screen.getByRole('textbox', 'Enter the session ID');
  const target = screen.getByRole('button', 'Import into Samples').first();
  await input.fill('missing');
  await expect(target).toBeVisible();
  await target.tap();
  await expect(screen.getByText(/Unknown Cursor session/).first()).toBeVisible();
  expect(query('SELECT count(*) FROM projection_threads WHERE deleted_at IS NULL')).toBe('2');
  await input.fill('cursor-42');
  await target.tap();
  await expect(input).not.toBeVisible();
  expect(query("SELECT provider_instance_id, json_extract(resume_cursor_json,'$.threadId') FROM provider_session_runtime")).toBe('cursor|cursor-42');
});

test('Droid, Oh My Pi and OpenCode import visible messages and bind their own cursors', async ({ screen, desktop, app }) => {
  await desktop.closeApp();
  killOrphanBackends();
  const cwd = home + '/samples';
  for (const [provider, folder, file, type] of [
    ['droid', '/droid-profile/.factory/sessions/sample', 'droid-42', 'session_start'],
    ['omp', '/.omp/agent/sessions/sample', '2026-01-01_omp-42', 'session'],
  ]) {
    mkdirSync(home + folder, { recursive: true });
    writeFileSync(home + folder + '/' + file + '.jsonl', [
      { type, cwd },
      { type: 'message', id: 't', message: { role: 'tool', content: 'hidden' } },
      { type: 'message', id: 'a', timestamp: '2026-01-01T00:00:01.000Z', message: { role: 'assistant', content: 'Reply from ' + provider } },
    ].map(row => JSON.stringify(row)).join('\n'));
  }
  const server = createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/session/opencode-42') {
      res.end(JSON.stringify({ directory: cwd }));
    } else if (req.url === '/session/opencode-42/message') {
      res.end(JSON.stringify([{ info: { id: 'a', role: 'assistant' }, parts: [{ type: 'text', text: 'Reply from opencode' }] }]));
    } else {
      res.writeHead(404).end();
    }
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing local OpenCode port');
    const base = { enabled: true, binaryPath: '/usr/bin/true', customModels: ['fixture'] };
    const settings = { providers: {
      droid: { ...base, profileDir: home + '/droid-profile' },
      omp: base,
      opencode: { ...base, serverUrl: 'http://127.0.0.1:' + address.port },
    }};
    writeFileSync(home + '/userdata/settings.json', JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
    requestLaunch();
    await app.open();
    await waitRail(screen);
    for (const [name, provider] of [['Droid', 'droid'], ['Oh My Pi', 'omp'], ['OpenCode', 'opencode']]) {
      await desktop.keyboard.press('ControlOrMeta+i');
      await screen.getByRole('button', 'Import from ' + name).tap();
      await screen.getByRole('textbox', 'Enter the session ID').fill(provider + '-42');
      const target = screen.getByRole('button', 'Import into Samples').first();
      await expect(target).toBeVisible();
      await target.tap();
      await expect(screen.getByText('Reply from ' + provider).first()).toBeVisible();
    }
    const rows = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
      "SELECT provider_instance_id, coalesce(json_extract(resume_cursor_json,'$.sessionId'),json_extract(resume_cursor_json,'$.openCodeSessionId')), text FROM provider_session_runtime JOIN projection_thread_messages USING(thread_id) ORDER BY provider_instance_id"
    ], { encoding: 'utf8' });
    expect(rows.trim().split('\n')).toEqual(['droid', 'omp', 'opencode'].map(id => id + '|' + id + '-42|Reply from ' + id));
  } finally {
    server.close();
  }
});

test('split chat selects a distinct thread and restores both panes after restart', async ({ screen, desktop, app }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+\\');
  await expect(screen.getByRole('textbox', 'Select a chat')).toBeVisible();
  await expect(b('Select chat First draft')).not.toBeVisible();
  await b('Select chat Second draft').tap();
  await expect(b('Active pane: Second draft')).toBeVisible();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await expect(b('Active pane: Second draft')).toBeVisible();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await b('Focus pane: First draft').tap();
  await expect(b('Active pane: First draft')).toBeVisible();
  await b('Split First draft below').tap();
  await expect(screen.getByRole('textbox', 'Select a chat')).toBeVisible();
  await b('Close pane: Empty pane').tap();
  await b('Close pane: First draft').tap();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await expect(b('Active pane: Second draft')).not.toBeVisible();
});

test('spaces and thread tabs persist and closing the active tab selects its neighbour', async ({ screen, desktop, app }) => {
  const b = (name: string) => screen.getByRole('button', name);
  await expect(b('Close First draft')).toBeVisible();
  await b('Second draft').tap();
  await expect(b('Close Second draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+1');
  await expect(b('Toggle Samples')).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+2');
  await expect(b('Toggle Samples')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+ArrowRight');
  await expect(b('Toggle Samples')).not.toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+ArrowLeft');
  await expect(b('Toggle Samples')).toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  const navigation = JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  expect(navigation.activeSpaceId).toBe('work');
  expect(navigation.openThreadTabs).toEqual(['first', 'second']);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await expect(b('Toggle Samples')).toBeVisible();
  await expect(b('Close Second draft')).toBeVisible();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await b('Open tab: First draft').tap();
  await expect(b('Active tab: First draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+Shift+u');
  await desktop.keyboard.press('ControlOrMeta+w');
  await expect(b('Close First draft')).not.toBeVisible();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await expect(screen.getByRole('image', 'Unread First draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Alt+Shift+s');
  await b('1 hour').tap();
  await b('Snooze').tap();
  await expect(screen.getByText('Snoozed')).toBeVisible();
  const rows = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    'SELECT thread_id FROM projection_threads WHERE snoozed_until IS NOT NULL'], {encoding:'utf8'});
  expect(rows.trim()).toBe('second');
});

test('recent views and thread shortcuts move between open conversations', async ({screen,desktop})=>{
  const b = (name: string) => screen.getByRole('button', name);
  await expect(b('Active tab: First draft')).toBeVisible();
  await b('Second draft').tap();
  await expect(b('Active tab: Second draft')).toBeVisible();
  await desktop.keyboard.press('Control+Tab');
  await expect(b('Active tab: First draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Control+ArrowRight');
  await expect(b('Active tab: Second draft')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Control+ArrowLeft');
  await expect(b('Active tab: First draft')).toBeVisible();
});

test('search project files and contents and edit a TypeScript symbol', async ({screen,desktop})=>{
  const b = (name: string) => screen.getByRole('button', name);
  const input = (name: string) => screen.getByRole('textbox', name);
  await desktop.keyboard.press('ControlOrMeta+p');
  await input('Search files').fill('more.ts');
  await expect(b('more.ts')).toBeVisible();
  await b('more.ts').tap();
  await expect(input('File editor')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+Shift+f');
  await input('Search file contents').fill('console.log');
  await expect(screen.getByText('Line 2')).toBeVisible();
  await b('example.ts').tap();
  await expect(screen.getByText('example.ts')).toBeVisible();
  await expect(input('File editor')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+ArrowUp');
  for(let index=0;index<7;index++) await desktop.keyboard.press('ArrowRight');
  await b('Editor commands').tap();
  await b('Find All References').tap();
  await expect(screen.getByText('1:7')).toBeVisible();
  await expect(screen.getByText('2:13')).toBeVisible();
  await desktop.keyboard.press('Escape');
  await b('Editor commands').tap();
  await b('Rename Symbol').tap();
  await input('Rename symbol').fill('result');
  await desktop.keyboard.press('Enter');
  await expect(b('Save file')).toBeEnabled();
  await b('Save file').tap();
  await expect(b('Save file')).toBeDisabled();
  expect(readFileSync(home+'/samples/example.ts','utf8')).toBe('const result = 42;\nconsole.log(result);\n');
});

test('editor jumps by symbol and line and shows diagnostics for unsaved text', async ({screen,desktop})=>{
  const b = (name: string) => screen.getByRole('button', name);
  const input = (name: string) => screen.getByRole('textbox', name);
  await desktop.keyboard.press('ControlOrMeta+p');
  await input('Search files').fill('example.ts');
  await b('example.ts').tap();
  await expect(input('File editor')).toBeVisible();
  await b('Editor commands').tap();
  await b('Go to Symbol').tap();
  await b('answer').tap();
  await b('Editor commands').tap();
  await b('Go to Line').tap();
  await input('Go to line').fill('2:13');
  await b('Go to 2:13').tap();
  await input('File editor').fill('const answer: number = "bad";');
  await b('Editor commands').tap();
  await b('Problems').tap();
  await b("Type 'string' is not assignable to type 'number'.").tap();
  await expect(b('Save file')).toBeEnabled();
  expect(readFileSync(home+'/samples/example.ts','utf8')).toContain('const answer = 42;');
});

test('working tree, staged files and checkpoint changes are navigable', async ({screen,desktop})=>{
  const b = (name: string) => screen.getByRole('button', name);
  const t = (name: string) => screen.getByText(name);
  execFileSync('git',['-C',home+'/samples','add','example.ts']);
  await desktop.keyboard.press('ControlOrMeta+d');
  await expect(b('Choose diff scope')).toBeVisible();
  await expect(t('0/2')).toBeVisible();
  await desktop.keyboard.press('Alt+ArrowDown');
  await expect(t('1/2')).toBeVisible();
  await desktop.keyboard.press('Alt+ArrowUp');
  await expect(t('2/2')).toBeVisible();
  await b('Choose diff scope').tap();
  await b('Staged').tap();
  await expect(t('0/1')).toBeVisible();
  await expect(t('+const answer = 42;')).toBeVisible();
  await b('Choose diff scope').tap();
  await b('Turn 1').tap();
  await b('Show whitespace changes').tap();
  await expect(t('+snapshot')).toBeVisible();
  await b('Choose diff scope').tap();
  await b('Conversation').tap();
  await expect(t('+snapshot')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+d');
  await expect(b('Choose diff scope')).not.toBeVisible();
});

test('find in thread counts literal occurrences and wraps in both directions',async({screen,desktop})=>{
  const search=screen.getByRole('textbox','Find in thread');
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+f');
  await search.fill('CAFFÈ');
  await expect(screen.getByText('1 / 3 results')).toBeVisible();
  await desktop.keyboard.press('Shift+Enter');
  await expect(screen.getByText('3 / 3 results')).toBeVisible();
  await desktop.keyboard.press('Enter');
  await expect(screen.getByText('1 / 3 results')).toBeVisible();
  await search.fill('[42]');
  await expect(screen.getByText('1 / 1 results')).toBeVisible();
  await desktop.keyboard.press('Escape');
  await expect(search).not.toBeVisible();
});

test('debugger uses the active source and breakpoint line and allows cancellation',async({screen,desktop})=>{
  const b = (name: string) => screen.getByRole('button', name);
  await desktop.keyboard.press('ControlOrMeta+Shift+f');
  await screen.getByRole('textbox','Search file contents').fill('console.log');
  await b('example.ts').tap();
  await expect(screen.getByRole('textbox','File editor')).toBeVisible();
  await b('Editor commands').tap();
  await b('Toggle Breakpoint').tap();
  await expect(screen.getByText('Breakpoints on lines 2')).toBeVisible();
  await b('Editor commands').tap();
  await b('Start Debugging').tap();
  await expect(screen.getByRole('textbox','Program')).toHaveValue('example.ts');
  await b('Stop on entry: Off').tap();
  await expect(b('Stop on entry: On')).toBeVisible();
  await b('Cancel').tap();
  await expect(b('Start debugging')).not.toBeVisible();
});

test('saving after an external modification preserves both versions',async({screen,desktop})=>{
  const input=screen.getByRole('textbox','File editor');
  await desktop.keyboard.press('ControlOrMeta+p');
  await screen.getByRole('textbox','Search files').fill('more.ts');
  await screen.getByRole('button','more.ts').tap();
  await input.fill('const local = 42;');
  writeFileSync(home+'/samples/more.ts','const external = 10;');
  await desktop.keyboard.press('ControlOrMeta+s');
  await expect(screen.getByText('File not saved')).toBeVisible();
  await expect(input).toHaveValue('const local = 42;');
  expect(readFileSync(home+'/samples/more.ts','utf8')).toBe('const external = 10;');
});

for (const adapter of ['cursor', 'droid', 'opencode-v1', 'opencode-v2']) {
  test('Git writing with ' + adapter + ' uses the selected instance and releases its session', async ({ screen, desktop, app }) => {
    await desktop.closeApp();
    killOrphanBackends();
    const provider = adapter.split('-')[0];
    const native = adapter === 'opencode-v2';
    const root = native ? '/api/session' : '/session';
    const model = { providerID: 'local', id: 'fixture', variant: 'high' };
    const requests: Record<string, any> = {};
    let stalled = false;
    const server = createServer(async (req, res) => {
      const path = req.url!;
      if (native && path === '/session') return res.writeHead(404).end();
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const raw = Buffer.concat(chunks).toString();
      requests[req.method + ' ' + path] = raw ? JSON.parse(raw) : true;
      if (stalled && path === root + '/writer/prompt') return;
      const text = JSON.stringify({ subject: 'Add ' + adapter + ' examples', body: '' });
      const content = [{ type: 'reasoning', text: 'ignore' }, { type: 'text', text }];
      res.setHeader('Content-Type', 'application/json');
      if (path === root) res.end(JSON.stringify({ id: 'writer' }));
      else if (path === root + '/writer/message') {
        res.end(JSON.stringify(native ? { data: [{ type: 'assistant', content }] } : { parts: content }));
      } else res.end('{}');
    });
    const config: Record<string, unknown> = { enabled: true, binaryPath: '/usr/bin/true' };
    try {
      const http = provider === 'opencode';
      if (http) {
        await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
        const address = server.address();
        if (!address || typeof address === 'string') throw new Error('Missing local OpenCode port');
        config.serverUrl = 'http://127.0.0.1:' + address.port;
      } else {
        const fixture = new URL('../scripts/local-acp-writing.py', import.meta.url);
        config.binaryPath = home + '/writer.py';
        writeFileSync(home + '/writer.py', readFileSync(fixture), { mode: 0o755 });
      }
      const settings = {
        providers: { [provider]: { enabled: false, binaryPath: '/usr/bin/false' } },
        providerInstances: { writer: { driver: provider, enabled: true, config } },
        textGenerationModelSelection: {
          provider, instanceId: 'writer', model: http ? 'local/fixture' : 'fixture',
          options: http ? { variant: 'high' } : [{ id: 'reasoningEffort', value: 'high' }],
        },
      };
      writeFileSync(home + '/userdata/settings.json', JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
      const git = (...args: string[]) => execFileSync('git', ['-C', home + '/samples', ...args], { encoding: 'utf8' }).trim();
      git('init', '--bare', '-q', home + '/remote.git');
      git('remote', 'add', 'origin', home + '/remote.git');
      requestLaunch();
      await app.open();
      await waitRail(screen);
      const button = (label: string) => screen.getByRole('button', label);
      await button('First draft').tap();
      await expect(screen.getByText('Caffè trovato')).toBeVisible();
      await desktop.keyboard.press('ControlOrMeta+d');
      if (native) {
        stalled = true;
        await expect(screen.getByText('+const answer = 42;')).toBeVisible();
        await button('Choose diff scope').tap();
        await button('Summarize diff').tap();
        await expect.poll(() => Boolean(requests['POST /api/session/writer/prompt'])).toBe(true);
        await button('Cancel summary').tap();
        await expect.poll(() => requests['DELETE /api/session/writer']).toBe(true);
        expect(requests['POST /api/session/writer/interrupt']).toBe(true);
        delete requests['DELETE /api/session/writer'];
        delete requests['POST /api/session/writer/interrupt'];
        delete requests['POST /api/session/writer/prompt'];
        stalled = false;
      }
      await button('Choose diff scope').tap();
      await button('Commit and push').tap();
      await expect(screen.getByText('+const answer = 42;')).toBeVisible();
      if (native || provider === 'cursor') {
        git('add', 'more.ts');
        const indexBefore = git('write-tree');
        stalled = true;
        writeFileSync(home + '/writer.wait', '');
        await button('Commit and push').tap();
        await expect.poll(() => native ? Boolean(requests['POST /api/session/writer/prompt']) : existsSync(home + '/writer.json')).toBe(true);
        await button('Cancel generation').tap();
        await expect(screen.getByText('Generation cancelled')).toBeVisible();
        expect(git('ls-remote', 'origin')).toBe('');
        expect(git('branch', '--list')).toBe('');
        expect(git('write-tree')).toBe(indexBefore);
        if (native) {
          expect(requests['POST /api/session/writer/interrupt']).toBe(true);
          expect(requests['DELETE /api/session/writer']).toBe(true);
          delete requests['DELETE /api/session/writer'];
        } else {
          const { cwd } = JSON.parse(readFileSync(home + '/writer.json', 'utf8'));
          expect(existsSync(cwd)).toBe(false);
        }
        rmSync(home + '/writer.wait');
        stalled = false;
      }
      if (provider === 'droid') {
        writeFileSync(home + '/writer.oversize', '');
        await button('Commit and push').tap();
        await expect(screen.getByText('ACP generation exceeds the output limit')).toBeVisible();
        rmSync(home + '/writer.oversize');
        expect(git('diff', '--cached', '--name-only')).toBe('');
        writeFileSync(home + '/writer.wait', '');
        await button('Commit and push').tap();
        await expect.poll(() => existsSync(home + '/writer.json')).toBe(true);
        writeFileSync(home + '/samples/later.ts', 'export const later = true;');
        rmSync(home + '/writer.wait');
        await expect(screen.getByText('The files changed. Review the changes again.')).toBeVisible();
        expect(git('diff', '--cached', '--name-only')).toBe('');
        rmSync(home + '/samples/later.ts');
        rmSync(home + '/writer.json');
        const previous = git('branch', '--show-current');
        writeFileSync(home + '/writer.wait', '');
        await button('Commit and push').tap();
        await expect.poll(() => existsSync(home + '/writer.json')).toBe(true);
        git('checkout', '-q', '-b', 'other');
        rmSync(home + '/writer.wait');
        await expect(screen.getByText('The current branch changed. Review the changes again.')).toBeVisible();
        expect(git('branch', '--list')).toBe('');
        expect(git('ls-remote', 'origin')).toBe('');
        git('checkout', '-q', '-b', previous);
        await button('Cancel').tap();
        await button('Choose diff scope').tap();
        await button('Commit and push').tap();
        await expect(screen.getByText('+const answer = 42;')).toBeVisible();
      }
      await button('Commit and push').tap();
      await expect(screen.getByText('Commit and push complete')).toBeVisible();
      expect(git('log', '-1', '--format=%s', '@{upstream}')).toBe('Add ' + adapter + ' examples');
      if (http) {
        expect(requests['DELETE ' + root + '/writer']).toBe(true);
        if (native) {
          expect(requests['POST /api/session'].permissions).toEqual([{ action: '*', resource: '*', effect: 'deny' }]);
          expect(requests['POST /api/session/writer/model'].model).toEqual(model);
          expect(requests['POST /api/session/writer/prompt'].text).toContain('const answer = 42');
        } else {
          expect(requests['POST /session'].permission).toEqual([{ permission: '*', pattern: '*', action: 'deny' }]);
          expect(requests['POST /session'].model).toEqual(model);
          const message = requests['POST /session/writer/message'];
          expect(message.model).toEqual({ providerID: 'local', modelID: 'fixture' });
          expect(message.variant).toBe('high');
          expect(message.parts[0].text).toContain('const answer = 42');
        }
      } else {
        const { cwd, pid } = JSON.parse(readFileSync(home + '/writer.json', 'utf8'));
        expect(existsSync(cwd)).toBe(false);
        let stopped = false;
        try {
          process.kill(pid, 0);
        } catch (error) {
          stopped = (error as NodeJS.ErrnoException).code === 'ESRCH';
        }
        expect(stopped).toBe(true);
      }
    } finally {
      if (server.listening) await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });
}

test('Git writing uses the selected account, model and instructions for a blank message', async ({ screen, desktop }) => {
  const git = (...args: string[]) => execFileSync('git', ['-C', home + '/samples', ...args], { encoding: 'utf8' }).trim();
  git('init', '--bare', '-q', home + '/remote.git');
  git('remote', 'add', 'origin', home + '/remote.git');
  const button = (label: string) => screen.getByRole('button', label);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await button('Models').tap();
  await button('Git text generation model').tap();
  await button('Codex / GPT-5.3 Codex').tap();
  await expect(button('Reset Git writing model to default')).toBeVisible();
  await button('Source control writing style').tap();
  await button('Custom instructions').tap();
  await screen.getByRole('textbox', 'Custom source control writing instructions').fill('Use an imperative title');
  await button('Close settings').tap();
  await desktop.keyboard.press('ControlOrMeta+d');
  await button('Choose diff scope').tap();
  await button('Commit and push').tap();
  await expect(screen.getByText('+const answer = 42;')).toBeVisible();
  await button('Commit and push').tap();
  await expect(screen.getByText('Commit and push complete')).toBeVisible();
  expect(git('log', '-1', '--format=%s')).toBe('Add both TypeScript examples');
  expect(git('rev-parse', 'HEAD')).toBe(git('rev-parse', '@{upstream}'));
});

test('summarize changes, commit on a feature branch, push and review a draft PR', async ({ screen, desktop }) => {
  const git = (...args: string[]) => execFileSync('git', ['-C', home + '/samples', ...args], { encoding: 'utf8' }).trim();
  git('checkout', '-q', '-b', 'main');
  git('commit', '--allow-empty', '-qm', 'Initial');
  git('init', '--bare', '-q', home + '/remote.git');
  git('remote', 'add', 'origin', home + '/remote.git');
  const button = (label: string) => screen.getByRole('button', label);
  const open = async (action: string) => {
    await button('Choose diff scope').tap();
    await button(action).tap();
  };
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await desktop.keyboard.press('ControlOrMeta+d');
  await expect(screen.getByText('+const answer = 42;')).toBeVisible();
  await open('Summarize diff');
  await expect(screen.getByText('Add two TypeScript examples')).toBeVisible();
  await button('Copy summary').tap();
  await expect.poll(() => execFileSync('pbpaste', { encoding: 'utf8' }).trim()).toBe('Add two TypeScript examples');
  await button('Close summary').tap();
  await open('Create PR');
  await expect(button('Commit, push and create PR')).toBeVisible();
  await button('Draft PR').tap();
  await button('Include local changes').tap();
  await expect(screen.getByText('No branch changes to include in a PR.')).toBeVisible();
  await button('Cancel').tap();
  await open('Commit');
  await button('Create feature branch').tap();
  await screen.getByRole('textbox', 'Commit message').fill('Save samples');
  await button('Commit').tap();
  await expect(screen.getByText('Commit complete')).toBeVisible();
  expect(git('branch', '--show-current')).toBe('feature/save-samples');
  expect(git('rev-list', '--count', 'main')).toBe('1');
  expect(git('ls-remote', 'origin')).toBe('');
  await open('Push');
  await expect(screen.getByText('No changes')).toBeVisible();
  await button('Push').tap();
  await expect(screen.getByText('Push complete')).toBeVisible();
  expect(git('rev-parse', 'HEAD')).toBe(git('rev-parse', '@{upstream}'));
  writeFileSync(home + '/samples/local.ts', 'const stillLocal = true;\n');
  await open('Create PR');
  await button('Include local changes').tap();
  await button('Draft PR').tap();
  await button('Create PR').tap();
  await expect(screen.getByText('Create PR complete')).toBeVisible();
  const pr = JSON.parse(readFileSync(home + '/pr.json', 'utf8'));
  expect(pr.isDraft).toBe(true);
  expect(pr.baseRefName).toBe('main');
  expect(pr.headRefName).toBe('feature/save-samples');
  expect(pr.title).toBe('Add TypeScript examples');
  expect(pr.body).toContain('Document the answer.');
  expect(git('status', '--porcelain')).toBe('?? local.ts');
  await open('Create PR');
  await expect(button('Open PR')).toBeVisible();
});

test('commit and push reviews the working tree and pushes to an isolated local remote',async({screen,desktop})=>{
  const git=(...args:string[])=>execFileSync('git',['-C',home+'/samples',...args],{encoding:'utf8'}).trim();
  git('init','--bare','-q',home+'/remote.git');
  git('remote','add','origin',home+'/remote.git');
  await desktop.keyboard.press('ControlOrMeta+d');
  await screen.getByRole('button','Choose diff scope').tap();
  await screen.getByRole('button','Commit and push').tap();
  await screen.getByRole('textbox','Commit message').fill('Save two examples');
  await expect(screen.getByText('+const answer = 42;')).toBeVisible();
  await screen.getByRole('button','Commit and push').tap();
  await expect(screen.getByText('Commit and push complete')).toBeVisible();
  expect(git('log','-1','--format=%s')).toBe('Save two examples');
  expect(git('rev-parse','HEAD')).toBe(git('rev-parse','@{upstream}'));
});

// The backend downloads the pinned Microsoft adapter on the first launch.
if (process.env.SYNARA_E2E_NODE_DEBUG === '1') {
  test('Node debugger steps through a local program and stops', async ({ screen, desktop }) => {
    const b = (name: string) => screen.getByRole('button', name);
    writeFileSync(home + '/samples/step.js', [
      'function twice(n) {',
      '  return n * 2;',
      '}',
      'const x = 3;',
      'const y = twice(x);',
      'console.log(y);',
      'setTimeout(() => {}, 15000);',
    ].join('\n'));
    await desktop.keyboard.press('ControlOrMeta+Shift+f');
    await screen.getByRole('textbox','Search file contents').fill('const x = 3');
    await b('step.js').tap();
    await b('Editor commands').tap();
    await b('Toggle Breakpoint').tap();
    await expect(screen.getByText('Breakpoints on lines 4')).toBeVisible();
    await b('Editor commands').tap();
    await b('Start Debugging').tap();
    await b('Start debugging').tap();
    await expect(screen.getByText(/step.js:4/)).toBeVisible({ timeout: 20000 });
    await b('Step over').tap();
    await expect(screen.getByText(/step.js:5/)).toBeVisible();
    await b('Step into').tap();
    await expect(screen.getByText(/step.js:2/)).toBeVisible();
    await b('Step out').tap();
    await expect(screen.getByText(/step.js:6/)).toBeVisible();
    await b('Continue').tap();
    await expect(screen.getByText('Running')).toBeVisible();
    await b('Stop').tap();
    await expect(b('Stop')).not.toBeVisible();
  });
}
