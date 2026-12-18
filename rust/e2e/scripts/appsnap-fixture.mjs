// Supply a known image in CI, where the bundled app may lack Screen Recording.
import { randomUUID } from 'node:crypto';
import { copyFileSync, mkdirSync } from 'node:fs';
import { createInterface } from 'node:readline';

const emit = (event) => console.log(JSON.stringify(event));
if (process.argv.includes('--watch')) {
  const dir = process.argv[process.argv.indexOf('--output-dir') + 1];
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  emit({ type: 'ready' });
  for await (const line of createInterface({ input: process.stdin })) {
    const [command, requestId, window] = line.split(' ');
    const appName = 'Preview';
    const windowTitle = 'AppSnap test fixture';
    if (command === 'list-windows') {
      emit({ type: 'windows', requestId, windows: [{ windowId: 42, appName, windowTitle }] });
    } else if (command === 'trigger' || (command === 'capture-window' && window === '42')) {
      const id = requestId ?? randomUUID();
      const name = 'appsnap-' + id + '.png';
      const path = dir + '/' + name;
      const capturedAt = new Date().toISOString();
      emit({ type: 'triggered', id, capturedAt });
      copyFileSync(process.env.SYNARA_HOME + '/appsnap-fixture', path);
      emit({ type: 'captured', id, capturedAt, name, path, sourceAppName: appName,
        sourceWindowTitle: windowTitle, sourceBundleIdentifier: 'dev.synara.fixture' });
    }
  }
} else {
  emit({ type: 'permissions', inputMonitoring: 'granted', screenRecording: 'granted' });
}
