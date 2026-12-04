import type { E2EConfig } from 'e2e';
import { desktop } from '@e2e-dev/desktop';

export default {
  targets: [{ name: 'macos', engine: desktop(), app: { appPath: 'SynaraShell.app' } }],
} satisfies E2EConfig;
