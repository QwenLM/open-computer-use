/**
 * @license
 * Copyright 2026 Qwen Team
 * SPDX-License-Identifier: Apache-2.0
 */

import { execFile } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import {
  access,
  chmod,
  mkdir,
  readFile,
  readdir,
  rename,
  rm,
  stat,
  writeFile,
} from 'node:fs/promises';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve, win32 } from 'node:path';
import { promisify } from 'node:util';

import {
  CHROME_BRIDGE_PROTOCOL_VERSION,
  CHROME_EXTENSION_IDS,
  CHROME_NATIVE_HOST_NAME,
  CHROME_NATIVE_HOST_REVISION,
  NATIVE_HOST_SUPPORTED_PLATFORMS,
} from './bridge/protocol.js';
import type { ChromeProfileDescriber } from './bridge/discovery.js';

export { NATIVE_HOST_SUPPORTED_PLATFORMS };

const execFileAsync = promisify(execFile);

const LAUNCHER_MARKER = '# qwen-browser-use native host';
const INSTALLATION_MARKER = '# installation ';
const WIN_LAUNCHER_MARKER = 'REM qwen-browser-use native host';
const WIN_INSTALLATION_MARKER = 'REM installation ';
const MANIFEST_FILE = CHROME_NATIVE_HOST_NAME + '.json';
const ALLOWED_ORIGINS = CHROME_EXTENSION_IDS.map(
  (id) => 'chrome-extension://' + id + '/',
);
const WINDOWS_REGISTRY_KEYS: readonly string[] = [
  `HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\${CHROME_NATIVE_HOST_NAME}`,
  `HKCU\\Software\\Chromium\\NativeMessagingHosts\\${CHROME_NATIVE_HOST_NAME}`,
  `HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\${CHROME_NATIVE_HOST_NAME}`,
];

export interface WindowsRegistry {
  getDefaultValue(keyPath: string): Promise<string | null>;
  setDefaultValue(keyPath: string, value: string): Promise<void>;
  deleteKey(keyPath: string): Promise<void>;
}

export interface NativeHostInstallOptions {
  nativeHostPath: string;
  homeDir?: string;
  localAppData?: string;
  nodePath?: string;
  platform?: NodeJS.Platform;
  registry?: WindowsRegistry;
}

export interface NativeHostInstallResult {
  launcherPath: string;
  manifestPaths: string[];
  skippedForeignPaths: string[];
}

export interface NativeHostStatus extends NativeHostInstallResult {
  installedPaths: string[];
  protocolVersion: number | null;
  hostRevision: number | null;
  nativeHostPath: string | null;
  ready: boolean;
}

interface InstalledHost {
  protocolVersion: number;
  revision: number;
  nativeHostPath: string;
  nodePath: string;
}

export async function installChromeNativeHost(
  options: NativeHostInstallOptions,
): Promise<NativeHostStatus> {
  const resolved = resolveOptions(options);
  if (resolved.platform === 'win32') {
    // Reject characters that cmd.exe cannot safely quote before touching disk
    // (and before access(), since Windows filesystems forbid quotes/newlines).
    cmdQuote(resolved.nodePath);
    cmdQuote(resolved.launcherPath);
  }
  const hostContents = await readFile(resolved.nativeHostPath, 'utf8');
  await access(
    resolved.nodePath,
    resolved.platform === 'win32' ? constants.R_OK : constants.X_OK,
  );
  const existingLauncher = await readExistingFile(resolved.launcherPath);
  if (
    existingLauncher !== null &&
    !isOwnedLauncher(existingLauncher, resolved.platform)
  ) {
    throw new Error(
      'Refusing to replace a foreign Native Host launcher: ' +
        resolved.launcherPath,
    );
  }
  await mkdir(dirname(resolved.launcherPath), {
    recursive: true,
    mode: 0o700,
  });
  const installedHostPath = join(
    dirname(resolved.launcherPath),
    'hosts',
    createHash('sha256').update(hostContents).digest('hex'),
    'native-host.mjs',
  );
  await mkdir(dirname(installedHostPath), { recursive: true, mode: 0o700 });
  const existingHost = await readExistingFile(installedHostPath);
  if (existingHost !== null && existingHost !== hostContents) {
    throw new Error(
      'Installed Native Host content has changed: ' + installedHostPath,
    );
  }
  await atomicWrite(installedHostPath, hostContents, 0o600, existingHost);
  const installation: InstalledHost = {
    protocolVersion: CHROME_BRIDGE_PROTOCOL_VERSION,
    revision: CHROME_NATIVE_HOST_REVISION,
    nativeHostPath: installedHostPath,
    nodePath: resolved.nodePath,
  };
  await atomicWrite(
    resolved.launcherPath,
    buildLauncherContents(
      resolved.platform,
      resolved.nodePath,
      installedHostPath,
      installation,
    ),
    0o700,
    existingLauncher,
  );

  await writeManifests(resolved);
  return await statusChromeNativeHost(options);
}

export class NativeHostNewerError extends Error {
  constructor(readonly installedProtocolVersion: number) {
    super(
      'The installed Browser Use Native Host speaks protocol ' +
        installedProtocolVersion +
        ', newer than this Qwen Code (protocol ' +
        CHROME_BRIDGE_PROTOCOL_VERSION +
        '). Update Qwen Code; the installed Host was left unchanged.',
    );
    this.name = 'NativeHostNewerError';
  }
}

/**
 * First-use setup. A usable Host of the same protocol and at least this
 * revision is reused rather than repointed at this CLI's copy, so CLIs from
 * different checkouts do not take turns replacing it. Never downgrades.
 */
export async function ensureChromeNativeHost(
  options: NativeHostInstallOptions,
): Promise<NativeHostStatus & { action: 'installed' | 'reused' }> {
  const status = await statusChromeNativeHost(options);
  if (
    status.protocolVersion !== null &&
    status.protocolVersion > CHROME_BRIDGE_PROTOCOL_VERSION
  )
    throw new NativeHostNewerError(status.protocolVersion);
  if (
    !status.ready ||
    status.protocolVersion !== CHROME_BRIDGE_PROTOCOL_VERSION ||
    (status.hostRevision ?? 0) < CHROME_NATIVE_HOST_REVISION
  ) {
    return { ...(await installChromeNativeHost(options)), action: 'installed' };
  }
  await writeManifests(resolveOptions(options));
  return { ...(await statusChromeNativeHost(options)), action: 'reused' };
}

export async function uninstallChromeNativeHost(
  options: NativeHostInstallOptions,
): Promise<NativeHostInstallResult> {
  const resolved = resolveOptions(options);
  const skippedForeignPaths: string[] = [];
  if (resolved.platform === 'win32') {
    const manifestFile = resolved.manifestFilePath!;
    const registry = resolved.registry!;
    for (const keyPath of resolved.manifestPaths) {
      const target = await registry.getDefaultValue(keyPath);
      if (target === null) continue;
      if (samePlatformPath(target, manifestFile, 'win32')) {
        await registry.deleteKey(keyPath);
      } else {
        skippedForeignPaths.push(keyPath);
      }
    }
    const manifestContents = await readExistingFile(manifestFile);
    if (manifestContents !== null) {
      if (isOwnedManifest(manifestContents, resolved.launcherPath, 'win32')) {
        await rm(manifestFile, { force: true });
      } else {
        skippedForeignPaths.push(manifestFile);
      }
    }
  } else {
    for (const manifestPath of resolved.manifestPaths) {
      const contents = await readExistingFile(manifestPath);
      if (contents === null) continue;
      if (isOwnedManifest(contents, resolved.launcherPath, resolved.platform)) {
        await rm(manifestPath, { force: true });
      } else {
        skippedForeignPaths.push(manifestPath);
      }
    }
  }

  const launcher = await readExistingFile(resolved.launcherPath);
  if (launcher !== null) {
    if (isOwnedLauncher(launcher, resolved.platform)) {
      await rm(resolved.launcherPath, { force: true });
      // The launcher is the only reference to the installed Host copies, so
      // they are unreachable once it is gone. A running Host keeps working:
      // its script is already loaded.
      await rm(join(dirname(resolved.launcherPath), 'hosts'), {
        recursive: true,
        force: true,
      });
    } else {
      skippedForeignPaths.push(resolved.launcherPath);
    }
  }
  return {
    launcherPath: resolved.launcherPath,
    manifestPaths: resolved.manifestPaths,
    skippedForeignPaths,
  };
}

export async function statusChromeNativeHost(
  options: NativeHostInstallOptions,
): Promise<NativeHostStatus> {
  const resolved = resolveOptions(options);
  const installedPaths: string[] = [];
  const skippedForeignPaths: string[] = [];
  let manifestReady = true;
  if (resolved.platform === 'win32') {
    const manifestFile = resolved.manifestFilePath!;
    const manifestContents = await readExistingFile(manifestFile);
    manifestReady =
      manifestContents !== null &&
      isOwnedManifest(manifestContents, resolved.launcherPath, 'win32');
    if (manifestContents !== null && !manifestReady) {
      skippedForeignPaths.push(manifestFile);
    }
    const registry = resolved.registry!;
    for (const keyPath of resolved.manifestPaths) {
      const target = await registry.getDefaultValue(keyPath);
      if (target === null) continue;
      if (samePlatformPath(target, manifestFile, 'win32')) {
        if (manifestReady) installedPaths.push(keyPath);
      } else {
        skippedForeignPaths.push(keyPath);
      }
    }
  } else {
    for (const manifestPath of resolved.manifestPaths) {
      const contents = await readExistingFile(manifestPath);
      if (contents === null) continue;
      if (isOwnedManifest(contents, resolved.launcherPath, resolved.platform)) {
        installedPaths.push(manifestPath);
      } else {
        skippedForeignPaths.push(manifestPath);
      }
    }
  }
  const launcher = await readExistingFile(resolved.launcherPath);
  const launcherOwned =
    launcher !== null && isOwnedLauncher(launcher, resolved.platform);
  if (launcherOwned) {
    installedPaths.push(resolved.launcherPath);
  } else if (launcher !== null) {
    skippedForeignPaths.push(resolved.launcherPath);
  }
  const installation = readInstallation(launcher, resolved.platform);
  const execCheckMode =
    resolved.platform === 'win32' ? constants.R_OK : constants.X_OK;
  return {
    launcherPath: resolved.launcherPath,
    manifestPaths: resolved.manifestPaths,
    installedPaths,
    skippedForeignPaths,
    protocolVersion: installation?.protocolVersion ?? null,
    hostRevision: installation?.revision ?? null,
    nativeHostPath: installation?.nativeHostPath ?? null,
    ready:
      installation !== null &&
      manifestReady &&
      launcherOwned &&
      installedPaths.length > 1 &&
      (await pathExists(installation.nativeHostPath, constants.R_OK)) &&
      (await pathExists(resolved.launcherPath, execCheckMode)) &&
      (await pathExists(installation.nodePath, execCheckMode)),
  };
}

function readInstallation(
  launcher: string | null,
  platform: NodeJS.Platform,
): InstalledHost | null {
  if (launcher === null || !isOwnedLauncher(launcher, platform)) return null;
  const line = launcher.split(/\r?\n/)[2];
  const marker =
    platform === 'win32' ? WIN_INSTALLATION_MARKER : INSTALLATION_MARKER;
  if (!line?.startsWith(marker)) return null;
  try {
    const value = JSON.parse(
      line.slice(marker.length),
    ) as Partial<InstalledHost>;
    if (
      Number.isInteger(value.protocolVersion) &&
      Number.isInteger(value.revision) &&
      typeof value.nativeHostPath === 'string' &&
      isPlatformAbsolute(value.nativeHostPath, platform) &&
      typeof value.nodePath === 'string' &&
      isPlatformAbsolute(value.nodePath, platform)
    )
      return value as InstalledHost;
  } catch {
    // Legacy launchers are upgraded by the explicit installer.
  }
  return null;
}

// Bytes scanned per extension storage file; the instance id is written once.
const MAX_STORAGE_FILE_BYTES = 8 * 1024 * 1024;

/**
 * Maps extension instance ids to Chrome profiles. The extension keeps its id
 * in `chrome.storage.local`, which Chrome stores per profile under
 * `Local Extension Settings/<extension id>`; LevelDB writes the short string
 * verbatim. Unmatched ids are omitted, so callers keep their fallback.
 */
export async function describeChromeProfiles(
  options: Pick<
    NativeHostInstallOptions,
    'homeDir' | 'localAppData' | 'platform'
  >,
  instanceIds: readonly string[],
): ReturnType<ChromeProfileDescriber> {
  const described: Awaited<ReturnType<ChromeProfileDescriber>> = new Map();
  if (instanceIds.length === 0) return described;
  const platform = options.platform ?? process.platform;
  if (!NATIVE_HOST_SUPPORTED_PLATFORMS.includes(platform)) return described;
  const browserRoots = browserProfileRoots(options, platform);
  for (const browserRoot of browserRoots) {
    const localState = await readExistingFile(join(browserRoot, 'Local State'))
      .then((contents) =>
        contents === null
          ? null
          : (JSON.parse(contents) as {
              profile?: {
                last_used?: unknown;
                info_cache?: Record<string, { name?: unknown }>;
              };
            }),
      )
      .catch(() => null);
    if (localState === null) continue;
    const browser = browserLabel(browserRoot);
    const infoCache = localState.profile?.info_cache ?? {};
    for (const profileDirectory of Object.keys(infoCache)) {
      if (!/^(Default|Profile \d+)$/.test(profileDirectory)) continue;
      // A store install and a build loaded from source store under their own
      // extension id, so both directories are searched.
      const storages = CHROME_EXTENSION_IDS.map((id) =>
        join(browserRoot, profileDirectory, 'Local Extension Settings', id),
      );
      const files: string[] = [];
      for (const storage of storages) {
        for (const file of await readdir(storage).catch(() => [] as string[]))
          files.push(join(storage, file));
      }
      for (const path of files) {
        if (!/\.(log|ldb)$/.test(path)) continue;
        const info = await stat(path).catch(() => undefined);
        if (!info?.isFile() || info.size > MAX_STORAGE_FILE_BYTES) continue;
        const bytes = await readFile(path).catch(() => undefined);
        if (bytes === undefined) continue;
        for (const id of instanceIds) {
          if (described.has(id) || !bytes.includes(id)) continue;
          const name = infoCache[profileDirectory]?.name;
          const profileName =
            typeof name === 'string' && name.trim() !== ''
              ? name.trim()
              : profileDirectory;
          described.set(id, {
            name: browser + ' · ' + profileName,
            lastUsed: localState.profile?.last_used === profileDirectory,
          });
        }
      }
    }
  }
  return described;
}

function browserProfileRoots(
  options: Pick<NativeHostInstallOptions, 'homeDir' | 'localAppData'>,
  platform: NodeJS.Platform,
): string[] {
  const homeDir = resolve(options.homeDir ?? nativeHostInstallHome());
  if (platform === 'win32') {
    const localAppData = resolveWindowsLocalAppData(options, homeDir);
    return [
      join(localAppData, 'Google', 'Chrome', 'User Data'),
      join(localAppData, 'Google', 'Chrome for Testing', 'User Data'),
      join(localAppData, 'Chromium', 'User Data'),
      join(localAppData, 'Microsoft', 'Edge', 'User Data'),
    ];
  }
  if (platform === 'darwin') {
    return [
      join(homeDir, 'Library/Application Support/Google/Chrome'),
      join(homeDir, 'Library/Application Support/Google/Chrome for Testing'),
      join(homeDir, 'Library/Application Support/Chromium'),
    ];
  }
  return [
    join(homeDir, '.config/google-chrome'),
    join(homeDir, '.config/google-chrome-for-testing'),
    join(homeDir, '.config/chromium'),
  ];
}

function resolveWindowsLocalAppData(
  options: Pick<NativeHostInstallOptions, 'homeDir' | 'localAppData'>,
  homeDir: string,
): string {
  if (options.localAppData?.trim()) return resolve(options.localAppData.trim());
  if (
    process.platform === 'win32' &&
    process.env['LOCALAPPDATA']?.trim() &&
    (options.homeDir === undefined ||
      samePlatformPath(homeDir, homedir(), 'win32'))
  ) {
    return resolve(process.env['LOCALAPPDATA'].trim());
  }
  return join(homeDir, 'AppData', 'Local');
}

function browserLabel(browserRoot: string): string {
  if (/Chrome for Testing|google-chrome-for-testing/.test(browserRoot))
    return 'Chrome for Testing';
  if (/Microsoft[/\\]Edge/i.test(browserRoot)) return 'Edge';
  if (/chromium/i.test(browserRoot)) return 'Chromium';
  return 'Chrome';
}

export function nativeHostInstallHome(
  environment: NodeJS.ProcessEnv = process.env,
): string {
  const configured = environment['QWEN_BROWSER_USE_INSTALL_HOME']?.trim();
  return resolve(configured ? configured : homedir());
}

function resolveOptions(options: NativeHostInstallOptions): {
  platform: NodeJS.Platform;
  nativeHostPath: string;
  nodePath: string;
  launcherPath: string;
  manifestFilePath?: string;
  manifestPaths: string[];
  registry?: WindowsRegistry;
} {
  const platform = options.platform ?? process.platform;
  if (!NATIVE_HOST_SUPPORTED_PLATFORMS.includes(platform)) {
    throw new Error(
      'Automatic Native Messaging installation supports macOS, Linux and Windows',
    );
  }
  const homeDir = resolve(options.homeDir ?? nativeHostInstallHome());
  const nativeHostPath = options.nativeHostPath;
  const nodePath = options.nodePath ?? process.execPath;
  if (
    !isPlatformAbsolute(nativeHostPath, platform) ||
    !isPlatformAbsolute(nodePath, platform)
  ) {
    throw new Error('Native Host and Node paths must be absolute');
  }
  if (platform === 'win32') {
    const baseDir = join(homeDir, '.qwen', 'browser-use');
    return {
      platform,
      nativeHostPath,
      nodePath,
      launcherPath: join(baseDir, 'host.cmd'),
      manifestFilePath: join(baseDir, MANIFEST_FILE),
      manifestPaths: [...WINDOWS_REGISTRY_KEYS],
      registry: options.registry ?? createWindowsRegistry(),
    };
  }
  const manifestRoots =
    platform === 'darwin'
      ? [
          'Library/Application Support/Google/Chrome/NativeMessagingHosts',
          'Library/Application Support/Google/Chrome for Testing/NativeMessagingHosts',
          'Library/Application Support/Chromium/NativeMessagingHosts',
        ]
      : [
          '.config/google-chrome/NativeMessagingHosts',
          '.config/google-chrome-for-testing/NativeMessagingHosts',
          '.config/chromium/NativeMessagingHosts',
        ];
  return {
    platform,
    nativeHostPath,
    nodePath,
    // Not `native-host.sh`: protocol 2 installers own and rewrite that path.
    launcherPath: join(homeDir, '.qwen/browser-use/host.sh'),
    manifestPaths: manifestRoots.map((root) =>
      join(homeDir, root, MANIFEST_FILE),
    ),
  };
}

async function writeManifests(
  resolved: ReturnType<typeof resolveOptions>,
): Promise<void> {
  const manifest =
    JSON.stringify(
      {
        name: CHROME_NATIVE_HOST_NAME,
        description: 'Qwen Browser Use',
        path: resolved.launcherPath,
        type: 'stdio',
        allowed_origins: ALLOWED_ORIGINS,
      },
      null,
      2,
    ) + '\n';
  if (resolved.platform === 'win32') {
    const manifestFile = resolved.manifestFilePath!;
    const existing = await readExistingFile(manifestFile);
    if (
      existing !== null &&
      !isOwnedManifest(existing, resolved.launcherPath, 'win32')
    ) {
      return;
    }
    await mkdir(dirname(manifestFile), { recursive: true, mode: 0o700 });
    await atomicWrite(manifestFile, manifest, 0o600, existing);
    const registry = resolved.registry!;
    for (const keyPath of resolved.manifestPaths) {
      const existingTarget = await registry.getDefaultValue(keyPath);
      if (
        existingTarget !== null &&
        !samePlatformPath(existingTarget, manifestFile, 'win32')
      ) {
        continue;
      }
      await registry.setDefaultValue(keyPath, manifestFile);
    }
    return;
  }
  for (const manifestPath of resolved.manifestPaths) {
    const existing = await readExistingFile(manifestPath);
    if (
      existing === null
        ? !(await pathExists(dirname(dirname(manifestPath))))
        : !isOwnedManifest(existing, resolved.launcherPath, resolved.platform)
    )
      continue;
    await mkdir(dirname(manifestPath), { recursive: true });
    await atomicWrite(manifestPath, manifest, 0o600, existing);
  }
}

function isOwnedManifest(
  contents: string,
  launcherPath: string,
  platform: NodeJS.Platform,
): boolean {
  try {
    const value = JSON.parse(contents) as Record<string, unknown>;
    return (
      value['name'] === CHROME_NATIVE_HOST_NAME &&
      value['type'] === 'stdio' &&
      typeof value['path'] === 'string' &&
      samePlatformPath(value['path'], launcherPath, platform) &&
      Array.isArray(value['allowed_origins']) &&
      value['allowed_origins'].length > 0 &&
      // A registration listing only some of our origins is an older install of
      // ours to upgrade; one naming any other extension belongs to someone else.
      value['allowed_origins'].every((origin) =>
        ALLOWED_ORIGINS.includes(origin as string),
      )
    );
  } catch {
    return false;
  }
}

function isOwnedLauncher(contents: string, platform: NodeJS.Platform): boolean {
  if (platform === 'win32') {
    return /^@echo off\r?\nREM qwen-browser-use native host\r?\n/.test(
      contents,
    );
  }
  return contents.startsWith('#!/bin/sh\n' + LAUNCHER_MARKER + '\n');
}

function buildLauncherContents(
  platform: NodeJS.Platform,
  nodePath: string,
  installedHostPath: string,
  installation: InstalledHost,
): string {
  if (platform === 'win32') {
    return [
      '@echo off',
      WIN_LAUNCHER_MARKER,
      WIN_INSTALLATION_MARKER + JSON.stringify(installation),
      `${cmdQuote(nodePath)} ${cmdQuote(installedHostPath)} %*`,
      '',
    ].join('\r\n');
  }
  return [
    '#!/bin/sh',
    LAUNCHER_MARKER,
    INSTALLATION_MARKER + JSON.stringify(installation),
    'exec ' +
      shellQuote(nodePath) +
      ' ' +
      shellQuote(installedHostPath) +
      ' "$@"',
    '',
  ].join('\n');
}

function isPlatformAbsolute(value: string, platform: NodeJS.Platform): boolean {
  return isAbsolute(value) || (platform === 'win32' && win32.isAbsolute(value));
}

function samePlatformPath(
  left: string,
  right: string,
  platform: NodeJS.Platform,
): boolean {
  if (platform !== 'win32') return left === right;
  const normalize = (value: string) =>
    (win32.isAbsolute(value) ? win32.normalize(value) : resolve(value))
      .replaceAll('/', '\\')
      .toLowerCase();
  return normalize(left) === normalize(right);
}

/**
 * Parse `reg.exe query <key> /ve` output across Windows locales where the
 * unnamed default value label and "(value not set)" placeholder are localized.
 */
export function parseWindowsRegDefaultOutput(stdout: string): string | null {
  for (const rawLine of stdout.split(/\r?\n/)) {
    const match = /^\s+[^\r\n]+?\s+REG_(?:EXPAND_)?SZ\s+(.+)$/.exec(rawLine);
    if (!match) continue;
    const value = match[1]!.trim();
    if (!value || /^\([^/\\:]+\)$/.test(value)) return null;
    return value;
  }
  return null;
}

function isRegNotFoundError(error: unknown): boolean {
  const err = error as
    | (Omit<NodeJS.ErrnoException, 'code'> & {
        code?: number | string;
        stderr?: string;
      })
    | undefined;
  if (err?.code !== 1) return false;
  const stderr = typeof err.stderr === 'string' ? err.stderr : '';
  return !/access is denied|拒绝访问/i.test(stderr);
}

function createWindowsRegistry(): WindowsRegistry {
  const regExe = `${process.env['SystemRoot'] || 'C:\\Windows'}\\System32\\reg.exe`;
  return {
    async getDefaultValue(keyPath: string): Promise<string | null> {
      try {
        const { stdout } = await execFileAsync(
          regExe,
          ['query', keyPath, '/ve'],
          {
            windowsHide: true,
          },
        );
        return parseWindowsRegDefaultOutput(stdout);
      } catch (error) {
        if (isRegNotFoundError(error)) return null;
        throw error;
      }
    },
    async setDefaultValue(keyPath: string, value: string): Promise<void> {
      if (value.endsWith('\\')) {
        throw new Error(
          `Windows registry value must not end with a backslash: ${value}`,
        );
      }
      await execFileAsync(
        regExe,
        ['add', keyPath, '/ve', '/t', 'REG_SZ', '/d', value, '/f'],
        { windowsHide: true },
      );
    },
    async deleteKey(keyPath: string): Promise<void> {
      try {
        await execFileAsync(regExe, ['delete', keyPath, '/f'], {
          windowsHide: true,
        });
      } catch (error) {
        if (isRegNotFoundError(error)) return;
        throw error;
      }
    },
  };
}

async function readExistingFile(path: string): Promise<string | null> {
  try {
    return await readFile(path, 'utf8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw error;
  }
}

async function atomicWrite(
  target: string,
  contents: string,
  mode: number,
  existingContents: string | null,
): Promise<void> {
  if (existingContents === contents) {
    if (
      process.platform !== 'win32' &&
      ((await stat(target)).mode & 0o777) !== mode
    ) {
      await chmod(target, mode);
    }
    return;
  }
  const temporary = target + '.' + randomUUID() + '.tmp';
  try {
    await writeFile(temporary, contents, { mode });
    if (process.platform !== 'win32') await chmod(temporary, mode);
    await rename(temporary, target);
  } finally {
    await rm(temporary, { force: true });
  }
}

async function pathExists(
  path: string,
  mode = constants.F_OK,
): Promise<boolean> {
  return await access(path, mode).then(
    () => true,
    () => false,
  );
}

function shellQuote(value: string): string {
  return "'" + value.replaceAll("'", "'\\''") + "'";
}

function cmdQuote(value: string): string {
  if (/["\r\n\0]/.test(value)) {
    throw new Error(`Unsupported character in Windows launcher path: ${value}`);
  }
  return '"' + value.replaceAll('%', '%%') + '"';
}
