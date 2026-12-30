/**
 * @license
 * Copyright 2026 Qwen Team
 * SPDX-License-Identifier: Apache-2.0
 */

import type { Locator, Page } from 'playwright-core';
import { describe, expect, it, vi } from 'vitest';

import type { TabState } from './runtime-state.js';
import { snapshotRefLocator, snapshotTab } from './snapshot.js';

describe('Playwright AI snapshots', () => {
  it('returns Playwright refs and preserves iframe refs', async () => {
    const raw = [
      '- generic [ref=e1]:',
      '  - button "Save" [ref=e2]',
      '  - iframe [ref=e3]:',
      '    - button "Inside" [ref=f1e2]',
    ].join('\n');
    const fixture = fakePage(raw);

    await expect(snapshotTab(tab(fixture.page))).resolves.toBe(raw);
    expect(fixture.ariaSnapshot).toHaveBeenCalledWith({ mode: 'ai' });
  });

  it.each([
    {
      name: 'roles and static content without cursor markers',
      lines: [
        '- generic [ref=e1]:',
        '  - gridcell "Acme Corp" [ref=e2]',
        '  - cell "Native Cell" [ref=e3]',
        '  - heading "Title" [level=1] [ref=e4]',
        '  - paragraph [ref=e5]: Static paragraph',
      ],
    },
    {
      name: 'quoted keys, link properties, and child containers',
      lines: [
        '- generic [ref=e1]:',
        `  - 'button "Cart: 3 items" [ref=e2]'`,
        '  - link "Docs" [ref=e3]:',
        '    - /url: /docs/intro',
        '  - link "Plain" [ref=e4]:',
        '    - generic [ref=e5]',
      ],
    },
    {
      name: 'nested nodes with and without pointer cursor markers',
      lines: [
        '- generic "pointer container" [ref=e1] [cursor=pointer]:',
        '  - img "Nested Image" [ref=e2]',
        `- 'generic "Total: 3 items" [ref=e3] [cursor=pointer]'`,
        `- 'generic "Total: 4 items" [ref=e4] [cursor=pointer]':`,
        '  - text: Details',
      ],
    },
    {
      name: 'page text containing node-like syntax',
      lines: [
        '- generic [ref=e1]:',
        '  - text: "[cursor=pointer] Click here to continue [ref=e7]"',
        `  - 'paragraph "Sponsored: [cursor=pointer]" [ref=e3]'`,
        '  - paragraph "Sponsored [cursor=pointer]" [ref=e4]',
        '  - text: |-',
        '      - button "This is page text, not a node"',
        '  - button "Real save" [ref=e2]',
      ],
    },
  ])('preserves $name verbatim', async ({ lines }) => {
    const raw = lines.join('\n');
    const fixture = fakePage(raw);

    await expect(snapshotTab(tab(fixture.page))).resolves.toBe(raw);
  });

  it('keeps later refs when one snapshot line exceeds the budget', async () => {
    const fixture = fakePage(
      [`- text: ${'x'.repeat(25_000)}`, '- button "Save" [ref=e2]'].join('\n'),
    );

    const result = await snapshotTab(tab(fixture.page));

    expect(result).toContain('- button "Save" [ref=e2]');
    expect(result).toContain('[truncated: snapshot exceeded 20000 characters]');
    expect(result.length).toBeLessThanOrEqual(20_000);
  });

  it('applies the fixed internal snapshot budget', async () => {
    const fixture = fakePage(`${'- button [ref=e1]\n'.repeat(2_000)}tail`);

    const result = await snapshotTab(tab(fixture.page));

    expect(result.length).toBeLessThanOrEqual(20_000);
    expect(result).toContain('[truncated: snapshot exceeded 20000 characters]');
  });

  it('uses only current Playwright aria refs', async () => {
    const fixture = fakePage(
      [
        '- button "Save" [ref=e1]',
        '- iframe [ref=e2]:',
        '  - button "Inside" [ref=f1e2]',
        '- button "Gone" [ref=e9]',
      ].join('\n'),
      {
        missing: new Set(['e9']),
      },
    );
    const state = tab(fixture.page);
    await snapshotTab(state);

    await expect(snapshotRefLocator(state, 'f1e2')).resolves.toBe(
      fixture.locators.get('f1e2')?.value,
    );
    // Emitted by the snapshot but matching no element right now.
    await expect(snapshotRefLocator(state, 'e9')).rejects.toMatchObject({
      code: 'INVALID_LOCATOR',
    });
    await expect(snapshotRefLocator(state, 'n1')).rejects.toMatchObject({
      code: 'INVALID_LOCATOR',
    });
  });

  it('rejects a ref that only an earlier snapshot emitted', async () => {
    const fixture = fakePage('- button "Save" [ref=e1]');
    const state = tab(fixture.page);
    await snapshotTab(state);
    await expect(snapshotRefLocator(state, 'e1')).resolves.toBe(
      fixture.locators.get('e1')?.value,
    );

    // A cross-document navigation restarts Playwright's ref numbering, so
    // the same ref string can now belong to a different element; the old
    // snapshot's refs must stop resolving.
    fixture.ariaSnapshot.mockResolvedValue('- link "Docs" [ref=e2]');
    await snapshotTab(state);

    await expect(snapshotRefLocator(state, 'e1')).rejects.toMatchObject({
      code: 'INVALID_LOCATOR',
    });
    await expect(snapshotRefLocator(state, 'e2')).resolves.toBe(
      fixture.locators.get('e2')?.value,
    );
  });

  it('redacts password input values while preserving non-password textboxes and refs', async () => {
    const raw = [
      '- form [ref=e1]:',
      '  - textbox "Email" [ref=e2]: alice@example.com',
      '  - textbox "Account Password" [ref=e3]: DummyTestPass_99',
      '  - textbox "Empty Password" [ref=e4]',
    ].join('\n');
    const fixture = fakePage(raw, {
      elements: new Map([
        ['e2', fakeDomElement({ tagName: 'INPUT', type: 'email' })],
        ['e3', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
        ['e4', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
      ]),
    });
    const state = tab(fixture.page);

    const result = await snapshotTab(state);

    expect(result).toBe(
      [
        '- form [ref=e1]:',
        '  - textbox "Email" [ref=e2]: alice@example.com',
        '  - textbox "Account Password" [ref=e3]: ••••••••',
        '  - textbox "Empty Password" [ref=e4]',
      ].join('\n'),
    );
    expect(result).not.toContain('DummyTestPass_99');
    // Empty password textbox has no value to inspect.
    expect(fixture.locators.has('e4')).toBe(false);
    // Masked password ref remains usable for subsequent actions.
    await expect(snapshotRefLocator(state, 'e3')).resolves.toBe(
      fixture.locators.get('e3')?.value,
    );
  });

  it('redacts password values across quoted keys, placeholder blocks, iframes, and text-security styles', async () => {
    const raw = [
      `- 'textbox "Password:" [active] [ref=e2]': "secret: #1"`,
      '- textbox "PIN" [ref=e3]:',
      '  - /placeholder: Enter PIN',
      '  - text: 482910',
      '- textbox "Masked Notes" [ref=e4]: hidden-via-css',
      '- iframe [ref=e5]:',
      '  - textbox "SSO Password" [ref=f1e2]: FrameSecret!',
    ].join('\n');
    const fixture = fakePage(raw, {
      elements: new Map([
        ['e2', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
        ['e3', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
        [
          'e4',
          fakeDomElement({
            tagName: 'INPUT',
            type: 'text',
            webkitTextSecurity: 'disc',
          }),
        ],
        ['f1e2', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
      ]),
    });

    const result = await snapshotTab(tab(fixture.page));

    expect(result).toBe(
      [
        `- 'textbox "Password:" [active] [ref=e2]': ••••••••`,
        '- textbox "PIN" [ref=e3]:',
        '  - /placeholder: Enter PIN',
        '  - text: ••••••••',
        '- textbox "Masked Notes" [ref=e4]: ••••••••',
        '- iframe [ref=e5]:',
        '  - textbox "SSO Password" [ref=f1e2]: ••••••••',
      ].join('\n'),
    );
  });

  it('fails closed when inspecting a filled textbox throws', async () => {
    const raw = '- textbox "Password" [ref=e2]: TransientSecret';
    const fixture = fakePage(raw, {
      throwingEvaluateRefs: new Set(['e2']),
    });

    const result = await snapshotTab(tab(fixture.page));

    expect(result).toBe('- textbox "Password" [ref=e2]: ••••••••');
  });

  it('ignores ref-like text inside labels, skips placeholder-only passwords, and redacts block scalar values', async () => {
    const raw = [
      '- textbox "Use [ref=e99] here" [ref=e2]: public-value',
      '- textbox "Empty with placeholder" [ref=e3]:',
      '  - /placeholder: Enter password',
      '- textbox "Multiline secret" [ref=e4]:',
      '  - text: |-',
      '      secret-line-1',
      '      secret-line-2',
      '- button "Submit" [ref=e5]',
    ].join('\n');
    const fixture = fakePage(raw, {
      elements: new Map([
        ['e2', fakeDomElement({ tagName: 'INPUT', type: 'text' })],
        ['e3', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
        [
          'e4',
          fakeDomElement({
            tagName: 'TEXTAREA',
            webkitTextSecurity: 'disc',
          }),
        ],
        ['e99', fakeDomElement({ tagName: 'INPUT', type: 'password' })],
      ]),
    });

    const result = await snapshotTab(tab(fixture.page));

    expect(result).toBe(
      [
        '- textbox "Use [ref=e99] here" [ref=e2]: public-value',
        '- textbox "Empty with placeholder" [ref=e3]:',
        '  - /placeholder: Enter password',
        '- textbox "Multiline secret" [ref=e4]:',
        '  - text: ••••••••',
        '- button "Submit" [ref=e5]',
      ].join('\n'),
    );
    expect(fixture.locators.has('e99')).toBe(false);
    expect(fixture.locators.has('e3')).toBe(false);
  });
});

function tab(page: Page): TabState {
  return { page } as unknown as TabState;
}

interface FakeDomElementSpec {
  tagName: string;
  type?: string;
  webkitTextSecurity?: string;
}

function fakeDomElement(spec: FakeDomElementSpec): Element {
  const attrs = new Map<string, string>();
  if (spec.type !== undefined) attrs.set('type', spec.type);
  const style = {
    getPropertyValue: (prop: string) =>
      prop === '-webkit-text-security' ? (spec.webkitTextSecurity ?? '') : '',
  };
  return {
    tagName: spec.tagName,
    type: spec.type ?? '',
    getAttribute: (name: string) => attrs.get(name) ?? null,
    ownerDocument: {
      defaultView: {
        getComputedStyle: () => style,
      },
    },
  } as unknown as Element;
}

function fakePage(
  snapshot: string,
  options: {
    missing?: ReadonlySet<string>;
    elements?: ReadonlyMap<string, Element>;
    throwingEvaluateRefs?: ReadonlySet<string>;
  } = {},
): {
  page: Page;
  ariaSnapshot: ReturnType<typeof vi.fn>;
  locators: Map<string, ReturnType<typeof fakeLocator>>;
} {
  const ariaSnapshot = vi.fn(async () => snapshot);
  const locators = new Map<string, ReturnType<typeof fakeLocator>>();
  const methods = {
    ariaSnapshot,
    locator: vi.fn((selector: string) => {
      const ref = selector.replace('aria-ref=', '');
      let locator = locators.get(ref);
      if (locator === undefined) {
        locator = fakeLocator(ref, options);
        locators.set(ref, locator);
      }
      return locator.value;
    }),
  };
  return {
    page: methods as unknown as Page,
    ariaSnapshot,
    locators,
  };
}

function fakeLocator(
  ref: string,
  options: {
    boxes?: ReadonlyMap<
      string,
      { x: number; y: number; width: number; height: number }
    >;
    missing?: ReadonlySet<string>;
    rootSnapshot?: string;
    elements?: ReadonlyMap<string, Element>;
    throwingEvaluateRefs?: ReadonlySet<string>;
  },
): {
  value: Locator;
  ariaSnapshot: ReturnType<typeof vi.fn>;
} {
  const ariaSnapshot = vi.fn(async () => '');
  const methods = {
    ariaSnapshot,
    count: vi.fn(async () => (options.missing?.has(ref) ? 0 : 1)),
    evaluateAll: vi.fn(
      async (fn: (elements: Element[]) => unknown): Promise<unknown> => {
        if (options.throwingEvaluateRefs?.has(ref)) {
          throw new Error('Execution context was destroyed');
        }
        const element = options.elements?.get(ref);
        return fn(element === undefined ? [] : [element]);
      },
    ),
  };
  return { value: methods as unknown as Locator, ariaSnapshot };
}
