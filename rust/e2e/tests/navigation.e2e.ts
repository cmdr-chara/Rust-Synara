import { throws } from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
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
  // An installed agy can keep writing its SQLite cache after the test app exits.
  // Analytics supplies its own archived conversation fixtures.
  writeFileSync(home + '/bin/agy', '#!/bin/sh\nexit 1\n', { mode: 0o755 });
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

test('Tasks edits a draft, delegates once and keeps the chat after unlink', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const box = (label: string) => screen.getByRole('textbox', label);
  const query = (sql: string) => execFileSync('sqlite3', ['-readonly', home + '/userdata/state.sqlite',
    '.timeout 1000', "ATTACH DATABASE 'file:" + home + "/userdata/native.sqlite?mode=ro' AS local", sql],
    { encoding: 'utf8' }).trim();
  await openFromMore(screen, 'Tasks');
  await box('New task').fill('Review coffee');
  await desktop.keyboard.press('Tab');
  await expect(box('Task prompt')).toHaveValue('Review coffee');
  await button('Cancel').tap();
  await button('Edit Review coffee').tap();
  await box('Task title').fill('Review beans');
  await box('Notes').fill('Check roast');
  await box('Due date (YYYY-MM-DD)').fill('2026-11-30');
  await button('Save task').tap();
  await expect(button('Complete Review beans')).toBeVisible();
  await expect.poll(() => query('SELECT notes || due_date FROM local.todos')).toBe('Check roast2026-11-30');
  await button('Delegate').tap();
  await expect(box('Task prompt')).toHaveValue('Review beans\n\nCheck roast');
  await box('Task prompt').fill('Quick chat test');
  await button('Start task').tap();
  await expect(button('Open chat')).toBeVisible();
  await expect.poll(() => query("SELECT count(*) FROM projection_thread_messages WHERE role='assistant' AND thread_id IN (SELECT thread_id FROM local.todos)")).toBe('1');
  const chat = query('SELECT thread_id FROM local.todos');
  await button('Kanban view').tap();
  await expect(button('Actions for Review beans')).toBeVisible();
  await button('List view').tap();
  await button('Open chat').tap();
  await expect(box('Message composer')).toBeVisible();
  await openFromMore(screen, 'Tasks');
  await button('Actions for Review beans').tap();
  await screen.getByRole('menuitem', 'Unlink chat').tap();
  await expect(button('Delegate')).toBeVisible();
  await button('Complete Review beans').tap();
  await button('Reopen Review beans').tap();
  await button('Actions for Review beans').tap();
  await screen.getByRole('menuitem', 'Delete').tap();
  await expect.poll(() => query('SELECT count(*) FROM local.todos')).toBe('0');
  await expect.poll(() => query("SELECT count(*) FROM projection_threads WHERE thread_id='" + chat + "' AND deleted_at IS NULL")).toBe('1');
});

test('Tasks delegates to the chosen existing chat and surfaces an approval', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await openFromMore(screen, 'Tasks');
  await screen.getByRole('textbox', 'New task').fill('Request island approval');
  await desktop.keyboard.press('Tab');
  await button('Target chat').tap();
  await screen.getByRole('menuitem', 'First draft').tap();
  await button('Start task').tap();
  await expect.poll(() => execFileSync('sqlite3', ['-readonly', home + '/userdata/state.sqlite',
    '.timeout 1000', "SELECT pending_approval_count, (SELECT count(*) FROM projection_pending_interactions WHERE thread_id='first' AND status='pending') FROM projection_threads WHERE thread_id='first'"],
    { encoding: 'utf8' }).trim()).toBe('1|1');
  await expect(screen.getByText('Waiting for your approval')).toBeVisible();
  await expect(screen.getByText('1 thing needs you')).toBeVisible();
  await button('Kanban view').tap();
  await expect(screen.getByTestId('kanban-col-1').getByRole('button', 'Edit Request island approval')).toBeVisible();
  await button('List view').tap();
  await button('Open chat').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await button('Allow once').tap();
  await expect.poll(() => execFileSync('sqlite3', ['-readonly', home + '/userdata/state.sqlite',
    '.timeout 1000', "SELECT count(*) FROM projection_thread_messages WHERE thread_id='first' AND role='user' AND text='Request island approval'"],
    { encoding: 'utf8' }).trim()).toBe('1');
});

test('Hubs opens its coordinator, manages linked projects and restores the chat', async ({ screen, desktop, app }) => {
  await desktop.closeApp();
  killOrphanBackends();
  configureMateProvider();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const button = (name: string) => screen.getByRole('button', name);
  const field = (name: string) => screen.getByRole('textbox', name);
  const pick = async (name: string) => {
    await button('Hub actions for Caffè Ops').tap();
    const item = screen.getByRole('menuitem', name);
    await item.tap();
    await expect(item).not.toBeVisible();
  };
  await openFromMore(screen, 'Hubs');
  await expect(screen.getByTestId('hubs-empty')).toBeVisible();
  await button('New hub').tap();
  await field('Hub name').fill('Caffè Ops');
  await field('Goal (optional)').fill('Review the build');
  await field('Instructions (optional)').fill('Always check tests.');
  await button('Coordinator model').tap();
  await button('model GPT-5.3 Codex').tap();
  await button('Create hub').tap();
  await expect(button('Hub actions for Caffè Ops')).toBeVisible();
  const read = (sql: string) => execFileSync('sqlite3', [
    '-readonly', home + '/userdata/state.sqlite', '.timeout 1000', sql,
  ], { encoding: 'utf8' }).trim();
  expect(read("SELECT workspace_root FROM projection_projects WHERE title='Caffè Ops'")).toMatch(/\/caffe-ops$/);
  expect(read('SELECT goal FROM project_agent_configs')).toBe('Review the build');
  expect(JSON.parse(read('SELECT coordinator_model_selection_json FROM project_agent_configs')))
    .toMatchObject({ provider: 'codex', model: 'gpt-5.3-codex' });
  await pick('Link Samples');
  await pick('Pause hub');
  await expect(screen.getByText('Paused')).toBeVisible();
  expect(read('SELECT linked_project_id FROM project_agent_linked_projects')).toBe('p');
  await pick('Resume hub');
  await expect(screen.getByText('Paused')).not.toBeVisible();
  await pick('Unlink Samples');
  await pick('Archive hub');
  await expect(screen.getByText('Archived')).toBeVisible();
  expect(read('SELECT count(*) FROM project_agent_linked_projects')).toBe('0');
  await pick('Restore hub');
  await expect(screen.getByText('Archived')).not.toBeVisible();
  const coordinator = read('SELECT coordinator_thread_id FROM project_agent_configs');
  expect(coordinator).toBeTruthy();
  const tab = button('Active tab: Caffè Ops');
  await expect(tab).toBeVisible();
  await openFromMore(screen, 'Tasks');
  await openFromMore(screen, 'Hubs');
  await expect(button('Hub actions for Caffè Ops')).toBeVisible();
  await expect(tab).toBeVisible();
  await expect(screen.getByTestId('hub-main')).not.toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  const change = (sql: string) => execFileSync('sqlite3', [
    '-bail', '-cmd', '.timeout 1000', home + '/userdata/state.sqlite', sql,
  ]);
  change(`
    INSERT INTO projection_thread_messages(message_id,thread_id,role,text,is_streaming,created_at,updated_at)
      SELECT 'hub-message',coordinator_thread_id,'user','Check the build',0,datetime('now'),datetime('now')
      FROM project_agent_configs;
    INSERT INTO project_agent_work_items(work_item_id,project_id,scope_key,task_index,state,revision,record_json)
      SELECT 'build',project_id,'build-check',0,'queued',1,json_object(
        'sourceThreadId',coordinator_thread_id,'sourceMessageId','hub-message',
        'title','Run checks','queueReason','Waiting for a worker',
        'progress',json('{"summary":"Preparing tests","steps":[{"id":"compile","text":"Compile","status":"inProgress"}]}'))
      FROM project_agent_configs;
  `);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await openFromMore(screen, 'Hubs');
  await expect(tab).toBeVisible();
  await expect(screen.getByText('Waiting for a worker')).toBeVisible();
  await button('Show progress for Run checks').tap();
  await expect(screen.getByText('Preparing tests')).toBeVisible();
  change(`UPDATE project_agent_work_items SET state='completed',revision=2,
    record_json=json_set(record_json,'$.resultSummary','All checks passed')`);
  await expect(screen.getByText('All checks passed')).toBeVisible();
  await expect(screen.getByText('Waiting for a worker')).not.toBeVisible();
  await button('Hide progress for Run checks').tap();
  await expect(screen.getByText('Preparing tests')).not.toBeVisible();
  await expect(button('Hub actions for Caffè Ops')).toBeVisible();
  execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "UPDATE project_agent_configs SET paused_at=datetime('now')"]);
  await expect(screen.getByText('Paused')).toBeVisible();
});

test('Automations saves a bounded heartbeat and edits it as a weekly run', async ({ screen }) => {
  const button = (name: string) => screen.getByRole('button', name);
  const field = (name: string) => screen.getByRole('textbox', name);
  const pick = async (name: string, choice: string | RegExp) => {
    await button(name).tap();
    const item = screen.getByRole('menuitem', choice);
    await item.tap();
    await expect(item).not.toBeVisible();
    await expect(button('Choosing…')).not.toBeVisible();
  };
  const read = () => JSON.parse(execFileSync('sqlite3', [
    '-readonly', '-json', home + '/userdata/state.sqlite', '.timeout 1000',
    'SELECT * FROM automation_definitions WHERE archived_at IS NULL',
  ], { encoding: 'utf8' }))[0];
  await openFromMore(screen, 'Automations');
  await screen.getByTestId('automations-new').tap();
  await field('Automation title').fill('Daily build');
  await field('Automation prompt').fill('Quick chat test');
  await pick('Automation model', 'Codex · GPT-5.3 Codex');
  await button('Fast mode').tap();
  await pick('Run mode', 'Heartbeat');
  await pick('Target chat', 'First draft');
  await pick('Schedule', 'Custom');
  await field('Interval').fill('45');
  await button('Interval unit').tap();
  await pick('Failure policy', 'Keep running');
  await pick('Notifications', 'Failed runs only');
  await field('Stop when').fill('The tests pass');
  await screen.getByRole('switch', 'Acknowledge Fast recurring loop').tap();
  await button('Create').tap();
  await expect(screen.getByText('Fast intervals require a limit of 10 runs or fewer.')).toBeVisible();
  await field('Run limit').fill('4');
  await button('Enable automation').tap();
  await button('Create').tap();
  await expect(button('Daily build')).toBeVisible();
  const saved = read();
  expect(JSON.parse(saved.model_selection_json)).toMatchObject({
    provider: 'codex', instanceId: 'codex', model: 'gpt-5.3-codex', options: { fastMode: true },
  });
  expect(JSON.parse(saved.schedule_json)).toEqual({ type: 'interval', everySeconds: 45 });
  expect(JSON.parse(saved.acknowledged_risks_json)).toContain('fast-interval');
  expect(saved.mode).toBe('heartbeat');
  expect(saved.target_thread_id).toBe('first');
  expect(saved.notification_policy).toBe('failed-runs-only');
  expect(saved.stop_after_consecutive_failures).toBeNull();
  expect(saved.max_iterations).toBe(4);
  expect(saved.enabled).toBe(0);
  expect(JSON.parse(saved.completion_policy_json).stopWhen).toBe('The tests pass');
  await button('Edit automation').tap();
  await expect(field('Stop when')).toHaveValue('The tests pass');
  await pick('Schedule', 'Weekly');
  await pick('Day of week', 'Friday');
  await field('Time of day').fill('15:45');
  await field('Timezone').fill('Europe/Rome');
  await pick('Run mode', 'Standalone');
  await pick('Checkout', 'Worktree');
  await button('Save').tap();
  await expect(field('Automation title')).not.toBeVisible();
  const edited = read();
  expect(edited.automation_id).toBe(saved.automation_id);
  expect(edited.target_thread_id).toBeNull();
  expect(edited.model_selection_json).toBe(saved.model_selection_json);
  expect(JSON.parse(edited.schedule_json)).toEqual({
    type: 'weekly', dayOfWeek: 5, timeOfDay: '15:45', timezone: 'Europe/Rome',
  });
  await button('Edit automation').tap();
  await pick('Run mode', 'Dedicated');
  await pick('Automation model', 'Cursor · GPT-5.3 Codex');
  await button('Save').tap();
  await expect(field('Automation title')).not.toBeVisible();
  const dedicated = read();
  expect(dedicated.mode).toBe('dedicated');
  expect(JSON.parse(dedicated.model_selection_json).options?.fastMode).toBeUndefined();
  expect(JSON.parse(dedicated.model_selection_json)).toMatchObject({
    provider: 'cursor', instanceId: 'cursor',
  });
});

test('Automations receives external proposals and enables Run now after acceptance', async ({ screen }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await openFromMore(screen, 'Automations');
  await expect(screen.getByTestId('automations-new')).toBeVisible();
  const database = home + '/userdata/state.sqlite';
  execFileSync('sqlite3', ['-bail', '-cmd', '.timeout 1000', database], { input: `
    INSERT INTO automation_definitions (automation_id,project_id,name,prompt,schedule_json,enabled,
      model_selection_json,runtime_mode,interaction_mode,worktree_mode,mode,stop_on_error,
      minimum_interval_seconds,retry_policy_json,misfire_policy,acknowledged_risks_json,
      iteration_count,created_at,updated_at,proposal_state)
    SELECT id,'p',id,'Review results','{"type":"manual"}',0,'{"provider":"codex","model":"gpt-5.3-codex"}',
      'approval-required','default','worktree','standalone',0,60,'{"type":"none"}','coalesce',
      '[]',0,datetime('now'),datetime('now'),'pending'
    FROM (SELECT 'Report A' AS id UNION ALL SELECT 'Report B');
  ` });
  await button('Report A').tap();
  await expect(button('Run now')).toBeDisabled();
  await expect(button('Edit automation')).not.toBeVisible();
  await button('Accept').tap();
  await expect(button('Pause')).toBeVisible();
  await expect(button('Run now')).toBeEnabled();
  await button('Report B').tap();
  await button('Dismiss').tap();
  await expect(button('Report B')).not.toBeVisible();
  expect(execFileSync('sqlite3', ['-readonly', database, '.timeout 1000',
    'SELECT proposal_state,enabled,archived_at IS NULL FROM automation_definitions ORDER BY automation_id',
  ], { encoding: 'utf8' }).trim()).toBe('accepted|1|1\ndismissed|0|0');
});

test('Tasks focuses quick add and expands the two most recent completions', async ({ screen, desktop }) => {
  const button = (name: string) => screen.getByRole('button', name);
  await openFromMore(screen, 'Tasks');
  await expect(screen.getByRole('textbox', 'New task')).toBeVisible();
  for (const title of ['Alpha', 'Beta', 'Gamma']) {
    await desktop.keyboard.press('ControlOrMeta+Alt+t');
    await desktop.keyboard.press('x');
    await expect(screen.getByRole('textbox', 'New task')).toHaveValue('x');
    await screen.getByRole('textbox', 'New task').fill(title);
    await desktop.keyboard.press('Enter');
    await button('Complete ' + title).tap();
    await expect(button('Reopen ' + title)).toBeVisible();
  }
  await expect(button('Reopen Alpha')).not.toBeVisible();
  await button('Show all 3 done').tap();
  await expect(button('Reopen Alpha')).toBeVisible();
  await button('Show less').tap();
  await expect(button('Reopen Alpha')).not.toBeVisible();
});

test('Usage analytics separates calendar periods and switches between tokens and cost', async ({ screen }) => {
  const timestamp = new Date().toISOString();
  const pricing = home + '/userdata/usage-pricing';
  mkdirSync(pricing, { recursive: true });
  const document = Object.fromEntries(Array.from({ length: 100 }, (_, id) => [
    'gpt-test-' + id, { input_cost_per_token: 0.01, output_cost_per_token: 0.02 },
  ]));
  document['gemini-3.1-pro-preview'] = document['gpt-test-1'];
  writeFileSync(pricing + '/litellm-prices.json', JSON.stringify({ fetchedAt: timestamp, document }));
  const archived = home + '/.codex/archived_sessions';
  mkdirSync(archived, { recursive: true });
  const usage = { type: 'token_usage_record', timestamp, payload: {
    response_id: 'response', model: 'gpt-test-1', usage: { input_tokens: 60, output_tokens: 5 },
  }};
  writeFileSync(archived + '/session.jsonl', [usage, usage].map(row => JSON.stringify(row)).join('\n'));
  const projects = home + '/userdata/provider-homes/claude/work/.claude/projects/demo';
  mkdirSync(projects, { recursive: true });
  writeFileSync(projects + '/session.jsonl', JSON.stringify({
    type: 'assistant', timestamp, costUSD: 0.14,
    message: { id: 'msg', model: 'claude-sonnet-4', usage: { input_tokens: 8, output_tokens: 2 } },
  }));
  const conversations = home + '/.gemini/antigravity-cli/conversations';
  mkdirSync(conversations, { recursive: true });
  // Step field 9 holds model 1016, three input tokens and two output tokens.
  execFileSync('sqlite3', [conversations + '/local.db', `
    CREATE TABLE steps(idx, step_type, metadata);
    INSERT INTO steps VALUES (1, 1, x'4a0708f80710031802');
  `]);
  const account = home + '/userdata/provider-homes/gemini/work/.gemini/antigravity-cli/conversations';
  mkdirSync(account, { recursive: true });
  execFileSync('sqlite3', [account + '/deleted.db', `
    CREATE TABLE steps(idx, step_type, metadata);
    INSERT INTO steps VALUES (1, 1, x'4a0708f80710031802');
  `]);
  execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', `
    INSERT INTO usage_analytics_deleted_tokens
      (thread_id, project_id, created_at, dispatch_origin, provider, model, tokens, antigravity_session_digest) VALUES
      ('deleted', 'p', strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'agent', 'antigravity', 'gemini-3.1-pro', 5,
       '${createHash('sha256').update('deleted').digest('hex')}');
    INSERT INTO usage_analytics_deleted_tokens
      (thread_id, project_id, created_at, dispatch_origin, provider, model, tokens) VALUES
      ('recent', 'p', strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'automation', 'codex', 'unknown', 426),
      ('earlier', 'p', strftime('%Y-%m-%dT%H:%M:%fZ','now','-10 days'), 'agent', 'codex', 'unknown', 107);
  `]);
  const button = (name: string) => screen.getByRole('button', name);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await button('Usage').tap();
  await button('Analytics').tap();
  await expect(screen.getByText('Tokens processed')).toBeVisible();
  await expect(screen.getByText('538').first()).toBeVisible();
  await button('Period: 7d').tap();
  await expect(screen.getByText('431').first()).toBeVisible();
  await expect(screen.getByText('+303%')).toBeVisible();
  await button('Metric: Cost').tap();
  await expect(screen.getByText('API cost')).toBeVisible();
  await button('Period: 1y').tap();
  await button('Metric: Tokens').tap();
  await expect(screen.getByText('538').first()).toBeVisible();
  await button('Usage scope: This Mac').tap();
  await expect(screen.getByText('85').first()).toBeVisible();
  await expect(screen.getByText('Local session files')).toBeVisible();
  await button('Metric: Cost').tap();
  await expect(screen.getByText('$0.91').first()).toBeVisible();
  await expect(screen.getByText('LiteLLM prices updated')).toBeVisible();
  await button('Usage scope: In Synara').tap();
  await button('Metric: Tokens').tap();
  await expect(screen.getByText('538').first()).toBeVisible();
  await button('Overview').tap();
  await expect(button('Sidebar usage rings: Weekly')).toBeVisible();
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

test('Worktrees rechecks linked conversations and deletes only archived chats on confirmation', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const repo = home + '/samples';
  const checkout = home + '/worktrees/samples/topic';
  const db = home + '/userdata/state.sqlite';
  const query = (sql: string) => execFileSync('sqlite3', [db, '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  await desktop.closeApp();
  killOrphanBackends();
  execFileSync('git', ['-C', repo, 'add', 'example.ts']);
  execFileSync('git', ['-C', repo, '-c', 'user.name=Fixture', '-c', 'user.email=test@example.test', 'commit', '-qm', 'base']);
  execFileSync('git', ['-C', repo, 'worktree', 'add', '--detach', checkout]);
  const path = checkout.replaceAll("'", "''");
  query(`UPDATE projection_threads SET worktree_path='${path}' WHERE thread_id='first';
    UPDATE projection_threads SET associated_worktree_path='${path}', archived_at=datetime('now') WHERE thread_id='second'`);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  const label = 'Fetch before creating worktrees';
  await screen.getByRole('textbox', 'Search settings').fill(label);
  await button(label).tap();
  const toggle = screen.getByRole('switch', label);
  await expect(toggle).toBeChecked();
  await toggle.tap();
  await expect.poll(() => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8')).fetchBeforeCreatingWorktree).toBe(false);
  await button('Reset Fetch before creating worktrees to default').tap();
  await expect(toggle).toBeChecked();
  await button('Delete').tap();
  await expect(screen.getByText('Delete worktree "topic"?')).toBeVisible();
  await button('Cancel').tap();
  const remaining = () => query('SELECT thread_id FROM projection_threads WHERE deleted_at IS NULL ORDER BY thread_id');
  expect(remaining()).toBe('first\nsecond');
  expect(existsSync(checkout)).toBe(true);
  await button('Delete').tap();
  await button('Confirm').tap();
  await expect(screen.getByText('No app-managed worktrees found yet.')).toBeVisible();
  expect(remaining()).toBe('first');
  expect(existsSync(checkout)).toBe(false);
  expect(existsSync(repo + '/example.ts')).toBe(true);
});

test('Recovery tools replay saved messages only after confirmation and refresh the selected chat', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const advanced = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByRole('textbox', 'Search settings').fill('Recovery tools');
    await button('Recovery tools').tap();
    await button('Repair state').waitFor();
  };
  await advanced();
  await expect(screen.getByText('What this does')).not.toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  const db = home + '/userdata/state.sqlite';
  execFileSync('sqlite3', [db], { input: `
    DELETE FROM projection_thread_messages;
    INSERT INTO orchestration_events (event_id,aggregate_kind,stream_id,stream_version,event_type,
      occurred_at,actor_kind,payload_json,metadata_json) VALUES
      ('msg-event','thread','first',1,'thread.message-sent','2025-11-02T00:00:00Z','user',
       '{"threadId":"first","messageId":"repaired","text":"Recovered from history","role":"user",
         "createdAt":"2025-11-02T00:00:00Z","updatedAt":"2025-11-02T00:00:00Z"}','{}');
  ` });
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('First draft').tap();
  await advanced();
  await button('Show').tap();
  await expect(button('Hide')).toBeVisible();
  await button('Repair state').tap();
  await button('Cancel').tap();
  const messages = () => execFileSync('sqlite3', [db, '.timeout 1000',
    'SELECT text FROM projection_thread_messages'], { encoding: 'utf8' }).trim();
  expect(messages()).toBe('');
  await button('Repair state').tap();
  await button('Confirm').tap();
  await expect(screen.getByText('Local state repaired')).toBeVisible();
  expect(messages()).toBe('Recovered from history');
  await expect(screen.getByText('What this does')).not.toBeVisible();
  await button('Close settings').tap();
  await expect(button('Message actions: Recovered from history')).toBeVisible();
});

function quitIsolatedShell() {
  // Request a normal, cancellable quit of the isolated bundle only.
  execFileSync('/usr/bin/osascript', ['-l', 'JavaScript', '-e', `
    ObjC.import('AppKit');
    const bundle = ${JSON.stringify(fileURLToPath(new URL('../SynaraShell.app', import.meta.url)))};
    const apps = ObjC.unwrap($.NSWorkspace.sharedWorkspace.runningApplications)
      .filter(app => ObjC.unwrap(app.bundleURL.path) === bundle ||
        ObjC.unwrap(app.executableURL.path) === bundle + '/Contents/MacOS/synara-shell-bin');
    if (apps.length !== 1) throw new Error('Expected one isolated shell, found ' + apps.length);
    if (!apps[0].terminate) throw new Error('macOS rejected the quit request');
  `]);
}

test('Quit resumes a running turn once and clears the claim after dispatch', async ({ screen, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await button('First draft').tap();
  await screen.getByRole('textbox', 'Message composer').fill('Wait for steering');
  await button('Send message').tap();
  await expect(screen.getByText('Ready for steering')).toBeVisible();
  quitIsolatedShell();
  await expect(screen.getByRole('checkbox', 'Resume chat automatically')).toBeChecked();
  await button('Quit').tap();
  const path = home + '/userdata/quit-resume.json';
  await expect.poll(() => existsSync(path)).toBe(true);
  const record = JSON.parse(readFileSync(path, 'utf8'));
  expect(record.threads.map((row: {threadId: string}) => row.threadId)).toEqual(['first']);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('First draft').tap();
  await expect(screen.getByText('Resumed after quit')).toBeVisible();
  expect(existsSync(path)).toBe(false);
  expect(existsSync(path + '.claimed')).toBe(false);
  const counts = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT COUNT(*) FROM projection_thread_messages WHERE thread_id='first' AND text='Resumed after quit'"], { encoding: 'utf8' });
  expect(counts.trim()).toBe('1');
});

test('Quit rechecks running chats and honors the resume opt-out across restart', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  await button('First draft').tap();
  await screen.getByRole('textbox', 'Message composer').fill('Wait for steering');
  await button('Send message').tap();
  await expect(screen.getByText('Ready for steering')).toBeVisible();
  quitIsolatedShell();
  await expect(screen.getByText('A chat is still running')).toBeVisible();
  await desktop.keyboard.press('Escape');
  await expect(button('Quit')).not.toBeVisible();
  await expect(screen.getByText('Ready for steering')).toBeVisible();
  quitIsolatedShell();
  await screen.getByRole('checkbox', 'Resume chat automatically').tap();
  await screen.getByRole('checkbox', 'Quit without asking').tap();
  await button('Quit').tap();
  const path = home + '/userdata/quit-resume.json';
  await expect.poll(() => existsSync(path)).toBe(true);
  expect(JSON.parse(readFileSync(path, 'utf8')).threads).toEqual([]);
  const settings = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  await expect.poll(() => settings().askBeforeQuitting).toBe(false);
  expect(settings().resumeChatsAfterQuit).toBe(false);
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await expect.poll(() => existsSync(path)).toBe(false);
  const states = execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT state FROM projection_turns WHERE thread_id='first' ORDER BY requested_at"], { encoding: 'utf8' });
  expect(states.trim()).toBe('completed\ninterrupted');
});

test('About opens the release archive and acknowledges an update only on dismissal', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const path = home + '/appearance-settings.json';
  const settings = () => JSON.parse(readFileSync(path, 'utf8'));
  const version = readFileSync(new URL('../../VERSION', import.meta.url), 'utf8').trim();
  expect(settings().lastSeenVersion).toBe(version);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await screen.getByRole('textbox', 'Search settings').fill('Release history');
  await button('Release history').tap();
  await expect(screen.getByText(version)).toBeVisible();
  await button('View release history').tap();
  const first = button('Version 2.4.1');
  const heading = screen.getByText('Follow a run from the Mac notch');
  await first.tap();
  await expect(heading).toBeVisible();
  await first.tap();
  await expect(heading).not.toBeVisible();
  await desktop.keyboard.press('Escape');
  await button('Close settings').tap();
  await desktop.closeApp();
  killOrphanBackends();
  writeFileSync(path, JSON.stringify({ ...settings(), lastSeenVersion: '1.6.6' }));
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button("Open What's new in v" + version).tap();
  await button('View changelog').tap();
  await expect(first).toBeVisible();
  await button('Back').tap();
  expect(settings().lastSeenVersion).toBe('1.6.6');
  await button('Got it').tap();
  await expect.poll(() => settings().lastSeenVersion).toBe(version);
});

test('AppSnap checks macOS permissions and restores the shortcut and sound', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const open = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-appsnap').tap();
    await button('Change shortcut').waitFor();
  };
  const prefs = () => JSON.parse(readFileSync(home + '/appearance-settings.json', 'utf8'));
  await open();
  const snapshot = home + '/appsnap-permissions.json';
  await expect.poll(() => existsSync(snapshot) && readFileSync(snapshot, 'utf8').trim().endsWith('}')).toBe(true);
  const permissions = JSON.parse(readFileSync(snapshot, 'utf8'));
  await button('Recheck').tap();
  for (const [key, title] of [['inputMonitoring', 'Input Monitoring'], ['screenRecording', 'Screen Recording']]) {
    if (permissions[key] === 'denied') await expect(button('Grant ' + title)).toBeVisible();
    else await expect(button('Grant ' + title)).not.toBeVisible();
  }
  await button('Change shortcut').tap();
  await desktop.keyboard.press('Control+c');
  await expect(screen.getByText(/interrupts the running program/)).toBeVisible();
  await desktop.keyboard.press('Control+8');
  await expect(button('Reset shortcut')).toBeVisible();
  await screen.getByRole('switch', 'Capture sound').tap();
  await expect.poll(() => prefs().appSnapPlaySound).toBe(false);
  expect(prefs().appSnapShortcut).toEqual({ kind: 'key-chord', modifier: 'control', key: 'Digit8' });
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await open();
  await expect(screen.getByText('⌃ Control + 8')).toBeVisible();
  expect(prefs().appSnapPlaySound).toBe(false);
  writeFileSync(home + '/appsnap-fixture', readFileSync(new URL('../../shell/assets/brand-paper.png', import.meta.url)));
  await screen.getByRole('switch', 'Enable AppSnap').tap();
  await expect(screen.getByText('Ready')).toBeVisible();
  await button('Close settings').tap();
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  // macOS dispatches registered global hotkeys before per-process keyboard events.
  execFileSync('/usr/bin/osascript', ['-e', 'tell application "System Events" to key code 28 using control down']);
  await button('Remove Preview — AppSnap test fixture').tap();
  await open();
  await screen.getByRole('switch', 'Enable AppSnap').tap();
  await expect.poll(() => prefs().enableAppSnap).toBe(false);
  await button('Reset shortcut').tap();
  await expect.poll(() => prefs().appSnapShortcut.kind).toBe('both-option-keys');
});

test('AppSnap picker restores a simulated capture and uploads its PNG to the selected thread', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  writeFileSync(home + '/appsnap-fixture', readFileSync(new URL('../../shell/assets/brand-paper.png', import.meta.url)));
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  await button('Add attachment').tap();
  await button('Attach a window').tap();
  await screen.getByTestId('extras-win-42').tap();
  const chip = button('Remove Preview — AppSnap test fixture');
  await expect(chip).toBeVisible();
  await desktop.closeApp();
  killOrphanBackends();
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('Second draft').tap();
  await expect(chip).not.toBeVisible();
  await button('First draft').tap();
  await expect(chip).toBeVisible();
  await screen.getByRole('textbox', 'Message composer').fill('Describe this test window');
  await button('Send message').tap();
  const query = () => execFileSync('sqlite3', ['-readonly', home + '/userdata/state.sqlite', '.timeout 1000',
    "SELECT attachments_json FROM projection_thread_messages WHERE thread_id='first' AND text='Describe this test window'"],
    { encoding: 'utf8' }).trim();
  await expect.poll(query).toContain('AppSnap - Preview - AppSnap test fixture - ');
  const [image] = JSON.parse(query());
  expect(image.mimeType).toBe('image/png');
  await expect.poll(() => readdirSync(home + '/paste-cache').filter(name => name.startsWith('appsnap-')).length).toBe(0);
});

test('External agents scopes a connection, renews pairing and revokes it', async ({ screen, desktop, app }) => {
  await desktop.closeApp();
  killOrphanBackends();
  configureMateProvider();
  writeFileSync(home + '/theme-mode', 'light');
  requestLaunch();
  await app.open();
  await waitRail(screen);
  const button = (label: string) => screen.getByRole('button', label);
  const toggle = (label: string) => screen.getByRole('switch', label);
  const query = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql],
    { encoding: 'utf8' }).trim();
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await screen.getByTestId('settings-nav-integrations').tap();
  await expect(screen.getByText('No connected agents')).toBeVisible();
  await screen.getByRole('textbox', 'Connection name').fill('Sandbox agent');
  await toggle('Access all of Synara').tap();
  await toggle('Samples').tap();
  await button('Review').tap();
  await expect(toggle('Run without approval prompts')).not.toBeChecked();
  await toggle('Use the shared local checkout').tap();
  await toggle('Send follow-up messages').tap();
  await button('Hide').tap();
  await button('Create connection').tap();
  await expect(button('Copy setup prompt')).toBeVisible();
  await expect(screen.getByText(/Connect this coding agent to Synara via MCP/)).toBeVisible();
  await expect(button('Copy example prompt')).toBeDisabled();
  expect(query('SELECT name, project_scope, capabilities_json FROM external_mcp_integrations')).toBe(
    'Sandbox agent|selected|["projects:read","tasks:create","tasks:wait","tasks:read","tasks:message","runtime:local"]');
  expect(query('SELECT project_id FROM external_mcp_integration_projects')).toBe('p');
  const created = query('SELECT created_at FROM external_mcp_pairing_codes');
  await button('Show').tap();
  await expect(screen.getByText(/^'.*'mcp' 'pair' '--code'/)).toBeVisible();
  const configuration = screen.getByText(/^\{\s*"mcpServers"/);
  await screen.getByTestId('external-config-scroll').scrollIntoView();
  await expect(configuration).toBeVisible();
  await button('Copy configuration').tap();
  await expect.poll(() => {
    const copied = execFileSync('pbpaste', { encoding: 'utf8' });
    return copied.includes('synara-external') && copied.includes('"serve"') && !copied.includes('--code');
  }).toBe(true);
  const server = JSON.parse(execFileSync('pbpaste', { encoding: 'utf8' })).mcpServers['synara-external'];
  const backend = fileURLToPath(new URL('../../app/target/debug/index', import.meta.url));
  expect(server.command).toBe(backend);
  const integration = query('SELECT integration_id FROM external_mcp_integrations');
  expect(server.args).toEqual(['mcp', 'serve', '--integration', integration, '--home-dir', home]);
  await button('Hide').tap();
  await button('Resume pairing').tap();
  await button('Copy setup prompt').scrollIntoView();
  await expect.poll(() => query('SELECT created_at FROM external_mcp_pairing_codes')).not.toBe(created);
  expect(query('SELECT count(*) FROM external_mcp_integrations')).toBe('1');
  await button('Copy setup prompt').tap();
  try {
    await expect.poll(() => {
      const prompt = execFileSync('pbpaste', { encoding: 'utf8' });
      return prompt.includes('synara_overview') && prompt.includes('codex mcp add') &&
        prompt.includes('claude mcp add') && prompt.includes('--code');
    }).toBe(true);
    const code = execFileSync('pbpaste', { encoding: 'utf8' }).match(/syn_pair_v1_[\w-]+/)?.[0];
    if (!code) throw new Error('Setup prompt did not include a pairing command');
    const pair = () => spawnSync(backend, ['mcp', 'pair', '--code', code, '--home-dir', home],
      { timeout: 5000, stdio: 'ignore' }).status;
    expect(pair()).toBe(0);
    expect(pair()).toBe(1);
  } finally {
    execFileSync('pbcopy', { input: '' });
  }
  await expect(button('Done')).toBeVisible();
  await expect(screen.getByText(/Pairing is already completed/)).toBeVisible();
  await expect(screen.getByText(/'mcp' 'pair' '--code'/)).not.toBeVisible();
  await app.screenshot('external-agents-light');
  const example = screen.getByText(/Use Synara to create a new task in the project named/);
  await screen.getByTestId('external-example-scroll').scrollIntoView();
  await expect(example).toBeVisible();
  await button('Done').scrollIntoView();
  const rpc = (method: string, params = {}) => {
    const input = JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }) + '\n';
    const response = JSON.parse(execFileSync(backend, server.args, { input, encoding: 'utf8', timeout: 15000 }));
    if (response.error) throw new Error(response.error.message);
    return response.result;
  };
  const call = (name: string, args = {}) => {
    const result = rpc('tools/call', { name, arguments: args });
    if (result.isError) throw new Error(result.content[0].text);
    return JSON.parse(result.content[0].text);
  };
  expect(rpc('initialize').serverInfo.name).toBe('synara-external');
  expect(rpc('tools/list').tools).toHaveLength(7);
  const overview = call('synara_overview');
  expect(overview.projects).toMatchObject([{ projectId: 'p', title: 'Samples' }]);
  expect(overview.projects[0].recentThreads).toBeUndefined();
  throws(() => call('synara_read_task', { threadId: 'first' }), /tasks:read-project/);
  const task = { projectId: 'p', requestId: 'local-task', model: 'gpt-5.3-codex', provider: 'codex',
    instanceId: 'codex', prompt: 'Quick chat test', environment: 'local' };
  throws(() => call('synara_create_task', { ...task, runtimeMode: 'full-access' }), /runtime:full-access/);
  throws(() => call('synara_create_task', { ...task, enableComputerControl: true }), /computer:control/);
  const createdTask = call('synara_create_task', task);
  expect(call('synara_create_task', task)).toEqual(createdTask);
  throws(() => call('synara_create_task', { ...task, prompt: 'Another plan' }), /different plan/);
  const threadId = createdTask.threadIds[0];
  expect(query("SELECT creation_source,env_mode,runtime_mode FROM projection_threads WHERE creation_source='external_mcp'"))
    .toBe('external_mcp|local|approval-required');
  expect(call('synara_wait_for_task', { threadId, timeoutMs: 6000 }).state).toBe('completed');
  expect(call('synara_read_task', { threadId }).messages.at(-1).text).toContain('Quick chat reply');
  const followUp = { threadId, requestId: 'second', message: 'Quick chat test again' };
  expect(call('synara_send_message', followUp)).toEqual(call('synara_send_message', followUp));
  expect(query("SELECT count(*) FROM projection_thread_messages WHERE text='Quick chat test again'")).toBe('1');
  await expect(screen.getByText(/Connection verified by Synara/)).toBeVisible();
  await screen.getByText('Connected').scrollIntoView();
  await expect(screen.getByText('Connected')).toBeVisible();
  await button('Done').tap();
  await desktop.closeApp();
  killOrphanBackends();
  writeFileSync(home + '/theme-mode', 'dark');
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await button('Help').tap();
  await button('Keyboard shortcuts').tap();
  await screen.getByTestId('settings-nav-integrations').tap();
  await button('Continue setup').scrollIntoView();
  await button('Continue setup').tap();
  await button('Copy setup prompt').scrollIntoView();
  await expect(screen.getByText(/Pairing is already completed/)).toBeVisible();
  await button('Show').tap();
  await expect(button('Copy pairing command')).not.toBeVisible();
  await screen.getByTestId('external-config-scroll').scrollIntoView();
  await expect(configuration).toBeVisible();
  await app.screenshot('external-agents-dark');
  await button('Done').scrollIntoView();
  await button('Done').tap();
  await button('Revoke').scrollIntoView();
  await button('Revoke').tap();
  await expect.poll(() => query('SELECT revoked_at IS NOT NULL FROM external_mcp_integrations')).toBe('1');
  expect(spawnSync(backend, server.args, { stdio: 'ignore', timeout: 5000 }).status).toBe(1);
  await expect(button('Create connection')).toBeVisible();
  await expect(button('Revoke')).not.toBeVisible();
});

test('Accounts keeps advanced overrides separate across edits and relaunch', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const field = (label: string) => screen.getByRole('textbox', label);
  const path = home + '/userdata/settings.json';
  const saved = () => JSON.parse(readFileSync(path, 'utf8')).settings;
  const open = async (mode: string) => {
    writeFileSync(home + '/theme-mode', mode);
    requestLaunch();
    await app.open();
    await waitRail(screen);
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-accounts').tap();
    await button('Edit Claude · Studio').tap();
    await expect(field('Command override')).not.toBeVisible();
    await button('Advanced').tap();
    await field('Claude credential directory').scrollIntoView();
    await expect(field('Claude credential directory')).toBeVisible();
  };
  await desktop.closeApp();
  killOrphanBackends();
  const settings = {
    providers: { codex: { accounts: [{ id: 'work', label: 'Work' }] } },
    providerInstances: {
      claudeAgent_studio: { driver: 'claudeAgent', displayName: 'Studio', config: { configDir: home + '/studio' } },
      claudeAgent_other: { driver: 'claudeAgent', displayName: 'Other', config: { cliAlias: 'shared' } },
    },
  };
  writeFileSync(path, JSON.stringify({ revision: 1, migrationVersion: 3, settings }));
  await open('light');
  await button('Accent color #2563eb for Studio').tap();
  await expect(button('Clear accent color')).toBeVisible();
  await field('Command override').fill('claude');
  await expect(screen.getByText(/Bare provider commands are reserved/)).toBeVisible();
  await field('Command override').fill('shared');
  await expect(screen.getByText(/already assigned to another account/)).toBeVisible();
  await field('Command override').fill('studio-cli');
  await field('Claude credential directory').fill(home + '/credentials');
  await app.screenshot('accounts-light');
  await button('Back').tap();
  await button('Edit Codex · Work').tap();
  await field('Shadow auth home').fill(home + '/shadow');
  await button('Advanced').tap();
  await field('Codex binary path').fill(home + '/codex-work');
  await button('Back').tap();
  await expect.poll(() => saved().providerInstances.codex_work?.config?.binaryPath).toBe(home + '/codex-work');
  expect(saved().providers.codex.accounts[0].shadowHomePath).toBe(home + '/shadow');
  expect(saved().providerInstances.claudeAgent_other.config).toEqual({ cliAlias: 'shared' });
  expect(saved().providerInstances.claudeAgent_studio.accentColor).toBe('#2563eb');
  expect(saved().providerInstances.claudeAgent_studio.config).toEqual({
    configDir: home + '/studio', cliAlias: 'studio-cli', secureStorageDir: home + '/credentials',
  });
  await desktop.closeApp();
  killOrphanBackends();
  await open('dark');
  await expect(screen.getByText('studio-cli')).toBeVisible();
  await app.screenshot('accounts-dark');
  await button('Copy').tap();
  await expect.poll(() => execFileSync('pbpaste', { encoding: 'utf8' })).toBe('studio-cli');
  await button('Clear accent color').tap();
  await expect(button('Clear accent color')).not.toBeVisible();
  await expect.poll(() => saved().providerInstances.claudeAgent_studio.accentColor).toBe(null);
  expect(saved().providerInstances.claudeAgent_studio.config.cliAlias).toBe('studio-cli');
});

test('MCP connectors filter presets, validate server URLs and review local commands', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const field = (label: string) => screen.getByRole('textbox', label);
  const open = async () => {
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-connectors').tap();
    await field('Search connectors').waitFor();
  };
  const path = home + '/userdata/secrets/mcp-connectors.bin';
  const saved = () => JSON.parse(readFileSync(path, 'utf8'));
  const probe = home + '/bin/probe.py';
  writeFileSync(probe, [
    'import json, os, sys',
    'request = json.loads(input())',
    'assert request["method"] == "initialize"',
    'assert sys.argv[1:] == ["one argument"]',
    'assert os.environ["REGION"] == "Rome"',
    'assert os.path.basename(os.getcwd()) == "samples"',
    'print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)',
  ].join('\n'));
  await open();
  await field('Search connectors').fill('SLACK');
  await expect(button('Connect Supabase')).not.toBeVisible();
  await button('Connect Slack').tap();
  await expect(field('Client ID')).toBeVisible();
  await expect(button('Open app setup')).toBeVisible();
  await desktop.keyboard.press('Escape');
  await field('Search connectors').fill('');
  await button('Add custom').tap();
  await field('Server URL').fill('http://example.com/mcp');
  await button('Continue').tap();
  await expect(screen.getByText(/Use https/)).toBeVisible();
  await field('Server URL').fill('https://mcp.supabase.com/mcp#fragment');
  await button('Continue').tap();
  await expect(screen.getByText('Connect Supabase')).toBeVisible();
  await button('Documentation').waitFor();
  await button('Cancel').tap();
  await button('Add local server').tap();
  await field('Local MCP URL').fill('https://example.com/mcp');
  await button('Continue').tap();
  await expect(screen.getByText(/Use a loopback address/)).toBeVisible();
  await button('Command (stdio)').tap();
  await field('Name').fill('Local example');
  await field('Command').fill('/usr/bin/python3');
  const args = field('Arguments (JSON array)');
  await args.fill('[1]');
  await button('Add server').tap();
  await expect(screen.getByText('Arguments must be an array of strings.')).toBeVisible();
  await args.fill(JSON.stringify([probe, 'one argument']));
  await field('Working directory').fill(home + '/samples');
  await field('Environment (JSON object, values hidden)').fill('{"REGION":"Rome"}');
  await button('Add server').tap();
  await expect(button('Disconnect Local example')).toBeVisible();
  await button('Details for Local example').tap();
  await expect(screen.getByText(/Environment keys .*REGION/)).toBeVisible();
  await expect(screen.getByText('Rome')).not.toBeVisible();
  expect(saved().stdio[0].status).toBe('connected');
  await desktop.closeApp();
  killOrphanBackends();
  const doc = saved();
  doc.proposals = [
    { proposal: { proposalId: 'remove', state: 'pending', action: 'remove', connector: doc.stdio[0] } },
    { proposal: { proposalId: 'new', state: 'pending', action: 'add' }, input: { ...doc.stdio[0], name: 'Updated example' } },
  ];
  writeFileSync(path, JSON.stringify(doc));
  requestLaunch();
  await app.open();
  await waitRail(screen);
  await open();
  await button('Dismiss Local example').tap();
  await expect(button('Dismiss Local example')).not.toBeVisible();
  await button('Review Updated example').tap();
  await expect(screen.getByText(/Adding this server runs/)).toBeVisible();
  await button('Approve').tap();
  await button('Disconnect Updated example').tap();
  await button('Cancel').tap();
  expect(saved().stdio.length).toBe(1);
  expect(saved().stdio[0].connectorId).toBe(doc.stdio[0].connectorId);
  expect(saved().proposals.map((p: typeof doc.proposals[number]) => p.proposal.state)).toEqual(['dismissed', 'accepted']);
  await button('Disconnect Updated example').tap();
  await button('Disconnect').tap();
  await expect(button('Disconnect Updated example')).not.toBeVisible();
  expect(saved().stdio.length).toBe(0);
});

test('MCP local HTTP servers connect without OAuth and release the probe session', async ({ screen }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const calls: string[] = [];
  const server = createServer((req, res) => {
    calls.push(req.method + ' ' + req.url);
    if (req.method === 'DELETE' && req.headers['mcp-session-id'] === 'example-session') {
      res.writeHead(204).end();
      return;
    }
    if (req.method !== 'POST' || req.url !== '/mcp') {
      res.writeHead(404).end();
      return;
    }
    let body = '';
    req.setEncoding('utf8');
    req.on('data', data => { body += data; });
    req.on('end', () => {
      const request = JSON.parse(body);
      if (request.method !== 'initialize') {
        res.writeHead(400).end();
        return;
      }
      res.writeHead(200, { 'Content-Type': 'application/json', 'Mcp-Session-Id': 'example-session' });
      res.end(JSON.stringify({ jsonrpc: '2.0', id: request.id, result: {
        protocolVersion: request.params.protocolVersion, capabilities: {}, serverInfo: { name: 'test', version: '1' },
      } }));
    });
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing loopback address');
    const url = 'http://127.0.0.1:' + address.port + '/mcp';
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-connectors').tap();
    await button('Add local server').tap();
    await screen.getByRole('textbox', 'Local MCP URL').fill(url + '#ignored');
    await button('Continue').tap();
    await button('Connect').tap();
    await expect(button('Disconnect 127.0.0.1')).toBeVisible();
    const saved = JSON.parse(readFileSync(home + '/userdata/secrets/mcp-connectors.bin', 'utf8'));
    expect(saved.connectors.map((row: { url: string; status: string; authKind: string }) =>
      [row.url, row.status, row.authKind])).toEqual([[url, 'connected', 'none']]);
    expect(calls).toEqual(['POST /mcp', 'DELETE /mcp']);
  } finally {
    await new Promise<void>(resolve => server.close(() => resolve()));
  }
});

test('MCP proposals request an OAuth app only after a challenge and preserve saved states', async ({ screen, desktop, app }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const calls: string[] = [];
  const server = createServer((req, res) => {
    calls.push(req.method + ' ' + req.url);
    if (req.url === '/mcp') {
      res.writeHead(401).end();
    } else if (req.url === '/.well-known/oauth-authorization-server') {
      const origin = 'http://' + req.headers.host;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ authorization_endpoint: origin + '/login', token_endpoint: origin + '/token' }));
    } else {
      res.writeHead(404).end();
    }
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing loopback address');
    const url = 'http://127.0.0.1:' + address.port + '/mcp';
    await desktop.closeApp();
    killOrphanBackends();
    const path = home + '/userdata/secrets/mcp-connectors.bin';
    mkdirSync(home + '/userdata/secrets', { recursive: true });
    writeFileSync(path, JSON.stringify({
      version: 1,
      connectors: [
        { connectorId: 'one', name: 'Cloud', status: 'needs-auth', url: 'https://example.org/mcp' },
        { connectorId: 'two', name: 'Offline', status: 'unreachable', url: url + '/offline' },
      ],
      proposals: [{ proposal: { action: 'add', state: 'pending', proposalId: 'pending' }, input: { name: 'Example', url } }],
    }));
    requestLaunch();
    await app.open();
    await waitRail(screen);
    await button('Help').tap();
    await button('Keyboard shortcuts').tap();
    await screen.getByTestId('settings-nav-connectors').tap();
    await expect(screen.getByText(/Needs sign-in/)).toBeVisible();
    await expect(screen.getByText(/Not running/)).toBeVisible();
    await button('Reconnect Cloud').tap();
    await expect(screen.getByText('https://example.org/mcp')).toBeVisible();
    await button('Cancel').tap();
    await button('Review Example').tap();
    await button('Connect').tap();
    await expect(screen.getByRole('textbox', 'Client ID')).toBeVisible();
    expect(calls).toEqual(['POST /mcp', 'GET /.well-known/oauth-authorization-server']);
    await button('Cancel').tap();
    expect(JSON.parse(readFileSync(path, 'utf8')).proposals[0].proposal.state).toBe('pending');
    await button('Dismiss Example').tap();
    await expect(button('Dismiss Example')).not.toBeVisible();
    expect(JSON.parse(readFileSync(path, 'utf8')).proposals[0].proposal.state).toBe('dismissed');
  } finally {
    await new Promise<void>(resolve => server.close(() => resolve()));
  }
});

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

test('Composer clarifies an automation and reviews generated fields without sending a turn', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const field = (label: string) => screen.getByRole('textbox', label);
  const read = (sql: string) => execFileSync('sqlite3', [
    '-readonly', home + '/userdata/state.sqlite', '.timeout 1000', sql,
  ], { encoding: 'utf8' }).trim();
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  const input = field('Message composer');
  await input.fill('/automation controlla il build');
  await desktop.keyboard.press('Enter');
  await expect(screen.getByText('When should the automation run?')).toBeVisible();
  await input.fill('ogni venerdì alle 15:45 per 4 volte finché passa');
  await desktop.keyboard.press('Enter');
  await expect(field('Stop when')).toHaveValue('passa');
  expect(read('SELECT count(*) FROM automation_definitions')).toBe('0');
  await button('Cancel').tap();
  await expect(input).toHaveValue('/automation controlla il build ogni venerdì alle 15:45 per 4 volte finché passa');
  await desktop.keyboard.press('Enter');
  await expect.poll(() => read('SELECT count(*) FROM automation_definitions')).toBe('1');
  await expect.poll(() => read('SELECT source_thread_id, target_thread_id, max_iterations, mode FROM automation_definitions'))
    .toBe('first|first|4|heartbeat');
  await expect(input).toHaveValue('');
  expect(JSON.parse(read('SELECT schedule_json FROM automation_definitions'))).toMatchObject({
    type: 'weekly', timeOfDay: '15:45', dayOfWeek: 5,
  });
  expect(JSON.parse(read('SELECT completion_policy_json FROM automation_definitions')).stopWhen).toBe('passa');
  await input.fill('please @automation: review the inbox on business days');
  await desktop.keyboard.press('Enter');
  await expect(field('Automation title')).toHaveValue('Inbox review');
  await expect(field('Automation prompt')).toHaveValue('Review the inbox using $triage.');
  await expect(field('Run limit')).toHaveValue('5');
  await expect(screen.getByText('Synara was not fully confident about the parsed automation fields.')).toBeVisible();
  await expect(screen.getByText('Skill reference kept in prompt')).toBeVisible();
  await screen.getByRole('switch', 'Acknowledge Auto fallback may use local checkout').tap();
  await button('Create').tap();
  await expect(input).toHaveValue('');
  expect(read("SELECT mode, source_thread_id, target_thread_id IS NULL FROM automation_definitions WHERE name='Inbox review'"))
    .toBe('dedicated|first|1');
  expect(read("SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'")).toBe('2');
  expect(read("SELECT count(*) FROM projection_thread_activities WHERE thread_id='first' AND kind='automation.created' AND json_extract(payload_json,'$.cadenceLabel') IS NOT NULL")).toBe('2');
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

test('Edit message resends the tail and Revert restores the workspace and conversation', async ({ screen, desktop }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const db = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  const workspace = home + '/samples';
  const original = readFileSync(workspace + '/example.ts', 'utf8');
  execFileSync('git', ['-C', workspace, 'add', '.']);
  execFileSync('git', ['-C', workspace, 'commit', '-qm', 'Initial']);
  for (const count of [0, 1]) {
    const ref = 'refs/synara/checkpoints/' + Buffer.from('first').toString('base64url') + '/turn/' + count;
    execFileSync('git', ['-C', workspace, 'update-ref', ref, 'HEAD']);
  }
  await button('First draft').tap();
  const user = button('Message actions: Caffè [42] e caffè');
  await user.tap();
  await button('Edit message').tap();
  const editor = screen.getByRole('textbox', 'Edit message');
  await expect(editor).toHaveValue('Caffè [42] e caffè');
  await editor.fill('Discarded change');
  await desktop.keyboard.press('Escape');
  await user.tap();
  await button('Edit message').tap();
  await editor.fill('Quick chat test revision');
  await button('Save and resend').tap();
  await expect(screen.getByText('Quick chat reply')).toBeVisible();
  await expect(screen.getByText('Caffè trovato')).not.toBeVisible();
  expect(db("SELECT text FROM projection_thread_messages WHERE message_id='m1'")).toBe('Quick chat test revision');
  expect(db("SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'")).toBe('2');
  await expect.poll(() => db("SELECT checkpoint_turn_count FROM projection_turns WHERE thread_id='first' AND checkpoint_status='ready'")).toBe('1');
  writeFileSync(workspace + '/example.ts', 'after checkpoint\n');
  const revised = button('Message actions: Quick chat test revision');
  await revised.tap();
  await button('Revert to message').tap();
  await expect(screen.getByText('Revert this thread to checkpoint 0?')).toBeVisible();
  await button('Cancel').tap();
  expect(readFileSync(workspace + '/example.ts', 'utf8')).toBe('after checkpoint\n');
  await revised.tap();
  await button('Revert to message').tap();
  await button('Confirm').tap();
  await expect.poll(() => db("SELECT kind || coalesce(json_extract(payload_json,'$.error'),'') FROM projection_thread_activities WHERE thread_id='first' AND kind LIKE 'checkpoint.revert.%' ORDER BY sequence DESC LIMIT 1")).toBe('checkpoint.revert.succeeded');
  expect(db("SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'")).toBe('0');
  expect(db("SELECT count(*) FROM projection_turns WHERE thread_id='first'")).toBe('0');
  expect(readFileSync(workspace + '/example.ts', 'utf8')).toBe(original);
  await expect(revised).not.toBeVisible();
  await expect(screen.getByText('Quick chat reply')).not.toBeVisible();
});

test('edit and revert pass only retained turns to the next provider session', async ({ screen }) => {
  const button = (label: string) => screen.getByRole('button', label);
  const db = (sql: string) => execFileSync('sqlite3', [home + '/userdata/state.sqlite', '.timeout 1000', sql], { encoding: 'utf8' }).trim();
  const workspace = home + '/samples';
  execFileSync('git', ['-C', workspace, 'add', '.']);
  execFileSync('git', ['-C', workspace, 'commit', '-qm', 'Initial']);
  const checkpoint = 'refs/synara/checkpoints/' + Buffer.from('first').toString('base64url') + '/turn/1';
  execFileSync('git', ['-C', workspace, 'update-ref', checkpoint, 'HEAD']);
  await button('First draft').tap();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  const input = screen.getByRole('textbox', 'Message composer');
  await input.fill('Quick chat test obsolete');
  await button('Send message').tap();
  await expect(screen.getByText('Quick chat reply')).toBeVisible();
  const ready = "SELECT count(*) FROM projection_turns WHERE thread_id='first' AND checkpoint_status='ready' AND checkpoint_turn_count=2";
  await expect.poll(() => db(ready)).toBe('1');
  await button('Message actions: Quick chat test obsolete').tap();
  await button('Edit message').tap();
  await screen.getByRole('textbox', 'Edit message').fill('Replace the second question');
  await button('Save and resend').tap();
  await expect(screen.getByText('Context retained')).toBeVisible();
  await expect.poll(() => db(ready)).toBe('1');
  expect(db("SELECT text FROM projection_thread_messages WHERE thread_id='first' AND role='user' ORDER BY created_at DESC LIMIT 1")).toBe('Replace the second question');
  await button('Message actions: Replace the second question').tap();
  await button('Revert to message').tap();
  await button('Confirm').tap();
  await expect(screen.getByText('Context retained')).not.toBeVisible();
  await expect(screen.getByText('Caffè trovato')).toBeVisible();
  expect(db("SELECT count(*) FROM projection_thread_messages WHERE thread_id='first'")).toBe('2');
  await input.fill('Continue after restoring');
  await button('Send message').tap();
  await expect(screen.getByText('Context restored')).toBeVisible();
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
  const outside = button('Message actions: Outside the fork');
  await expect(outside).toBeVisible();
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
  await expect(outside).not.toBeVisible();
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
      const chunks: Buffer[] = [];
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
