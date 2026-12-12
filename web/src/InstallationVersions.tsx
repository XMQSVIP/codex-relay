import type { Installation } from './api';

export function InstallationVersions({ installation }: { installation: Installation }) {
  // A standalone backend also sends a clientInfo value, using the CLI version.
  const desktop = !!installation.desktopExecutable && !installation.manuallyConfigured;
  const backend = installation.appServerVersion?.replace(/^codex-cli /, '');
  return (
    <>
      {desktop && (
        <div>
          <dt>官方桌面版本</dt>
          <dd>
            <code>{installation.nativeClientInfo?.version ?? '未读取到版本'}</code>
          </dd>
        </div>
      )}
      <div>
        <dt>{desktop ? '内置后端版本' : '原生后端版本'}</dt>
        <dd>
          <code>{backend ?? '未读取到版本'}</code>
        </dd>
      </div>
    </>
  );
}
