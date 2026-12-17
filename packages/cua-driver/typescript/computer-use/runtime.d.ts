import type { ComputerUse, CallOptions, AXObservationOptions } from './index.js';
import type { Browser, BrowserTab } from '@qwen-code/browser-use';
export interface RuntimeOutput {
  write(value: unknown, meta?: { tag?: { source: 'cua.state'; app: string }; advisory?: { items: string[]; count: number } }): void;
  emitImage(value: string | Uint8Array, meta?: { tag: { source: 'cua.state'; app: string } }): void | Promise<void>;
  readonly signal?: AbortSignal;
}
export interface ObservationOptions extends AXObservationOptions {
  emit?: boolean;
  disableDiffing?: boolean;
  full?: boolean;
}
export type WaitMatch = { text: string } | { element: { role: string; name?: string } | { role?: string; name: string } };
export type WaitCondition = WaitMatch | { gone: WaitMatch } | { window: 'opened' | 'closed' } | { surface: 'menu' | 'sheet' | 'dialog' | 'alert' };
export interface ActionOptions extends CallOptions {
  waitFor?: WaitCondition;
  waitTimeoutMs?: number;
}
export interface WaitResult { met: boolean; elapsedMs: number }
export interface CombinedObservation { state: string; screenshot?: Uint8Array }
export type CoordPoint = { x: number; y: number } | [x: number, y: number];
export type AppPoint = number | CoordPoint;
export type ScrollDirection = 'up' | 'down' | 'left' | 'right' | 'u' | 'd' | 'l' | 'r';
export interface RuntimeApp {
  readonly name: string;
  getAXState(options?: ObservationOptions): Promise<string>;
  getScreenshot(options?: CallOptions & { emit?: boolean }): Promise<Uint8Array>;
  getAXStateAndScreenshot(options?: ObservationOptions): Promise<CombinedObservation>;
  waitFor(condition: WaitCondition, options?: CallOptions & { timeoutMs?: number }): Promise<WaitResult>;
  click(point: AppPoint, options?: ActionOptions & { key?: string | string[]; button?: 'left' | 'right' | 'middle'; count?: number }): Promise<void>;
  click(x: number, y: number, options?: ActionOptions & { key?: string | string[]; button?: 'left' | 'right' | 'middle'; count?: number }): Promise<void>;
  doubleClick(point: AppPoint, options?: ActionOptions): Promise<void>;
  doubleClick(x: number, y: number, options?: ActionOptions): Promise<void>;
  rightClick(point: AppPoint, options?: ActionOptions): Promise<void>;
  rightClick(x: number, y: number, options?: ActionOptions): Promise<void>;
  scroll(point: AppPoint, options: ActionOptions & { direction: ScrollDirection; amount?: number }): Promise<void>;
  scroll(point: AppPoint, direction: ScrollDirection, amount?: number, options?: ActionOptions): Promise<void>;
  drag(options: ActionOptions & { fromX: number; fromY: number; toX: number; toY: number }): Promise<void>;
  setValue(element: number, value: string, options?: ActionOptions): Promise<void>;
  performSecondaryAction(element: number, action: string, options?: ActionOptions): Promise<void>;
  typeText(text: string, options?: ActionOptions): Promise<void>;
  paste(text: string, options?: ActionOptions): Promise<void>;
  selectText(element: number, text: string, options?: ActionOptions): Promise<void>;
  pressKey(key: string, options?: ActionOptions & { modifiers?: string[] }): Promise<void>;
  hotkey(keys: string[] | string, options?: ActionOptions): Promise<void>;
  hotkey(...keys: [...string[], ActionOptions] | string[]): Promise<void>;
}
export interface RuntimeDesktop {
  getScreenshot(options?: CallOptions & { emit?: boolean }): Promise<Uint8Array>;
  click(point: CoordPoint, options?: CallOptions & { key?: string | string[]; button?: 'left' | 'right' | 'middle'; count?: number }): Promise<void>;
  click(x: number, y: number, options?: CallOptions & { key?: string | string[]; button?: 'left' | 'right' | 'middle'; count?: number }): Promise<void>;
  doubleClick(point: CoordPoint, options?: CallOptions): Promise<void>;
  doubleClick(x: number, y: number, options?: CallOptions): Promise<void>;
  rightClick(point: CoordPoint, options?: CallOptions): Promise<void>;
  rightClick(x: number, y: number, options?: CallOptions): Promise<void>;
  scroll(point: CoordPoint, options: CallOptions & { direction: ScrollDirection; amount?: number }): Promise<void>;
  scroll(point: CoordPoint, direction: ScrollDirection, amount?: number, options?: CallOptions): Promise<void>;
  drag(options: CallOptions & { fromX: number; fromY: number; toX: number; toY: number }): Promise<void>;
  typeText(text: string, options?: CallOptions): Promise<void>;
  pressKey(key: string, options?: CallOptions & { modifiers?: string[] }): Promise<void>;
  hotkey(keys: string[] | string, options?: CallOptions): Promise<void>;
  hotkey(...keys: [...string[], CallOptions] | string[]): Promise<void>;
  keyDown(key: string, options?: CallOptions): Promise<void>;
  keyUp(key: string, options?: CallOptions): Promise<void>;
}
export interface CuaRuntime {
  readonly desktop: RuntimeDesktop;
  getBrowser(selector?: string | { id: string }): Promise<Browser>;
  getTab(reference: string | { url: string }, options?: { browser?: string | { id: string } }): Promise<BrowserTab>;
  createBrowserTab(browser?: string | { id: string }, url?: string): Promise<BrowserTab>;
  [Symbol.asyncDispose](): Promise<void>;
  rewriteDocumentation(): string;
  getState(options?: CallOptions & { emit?: boolean }): Promise<string>;
  getApp(selector: string, options?: ObservationOptions): Promise<RuntimeApp>;
}
export function createCua(output: RuntimeOutput, options?: { computer?: ComputerUse; browserEnabled?: boolean }): CuaRuntime;
