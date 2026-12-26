// What the window asks of an engine that answers slowly while a capture runs (#396). The engine
// here is a stand-in behind a port of its own: it answers with what the real one said of an opened
// capture, but late, and as if the capture were still running and growing.
import { expect, test, type ElectronApplication, type Page } from '@playwright/test';
import { fixture, start } from './helpers';

interface Asked {
  total: number;
  under: number;
  /** The most of a kind that waited for an answer at once. */
  most: number;
}
type Kinds = Record<'minimap' | 'live' | 'devices', Asked>;

/** Longer than the minimap's pace (0.5 s) and the look for devices (2 s). */
const SLOW_MS = 2500;

async function standIn(app: ElectronApplication, page: Page): Promise<void> {
  const said = await page.evaluate(async () => {
    const { call } = (window as unknown as { logica: { call(c: string, i: unknown): Promise<Record<string, unknown>> } }).logica;
    const session = (await call('session.get', {})) as { captures: { id: string; sampleCount: number; state: string }[] };
    const capture = session.captures[0]!;
    const wave = await call('waveform.get', { capture: capture.id, from: 0, to: capture.sampleCount, buckets: 1000 });
    capture.state = 'capturing';
    return { session, wave, devices: await call('device.list', {}) };
  });
  await app.evaluate(
    ({ BrowserWindow, MessageChannelMain }, { said, slow }) => {
      const kind = (): { total: number; under: number; most: number } => ({ total: 0, under: 0, most: 0 });
      const asked: Record<string, ReturnType<typeof kind>> = { minimap: kind(), live: kind(), devices: kind() };
      (globalThis as unknown as { __asked: unknown }).__asked = asked;
      const { port1, port2 } = new MessageChannelMain();
      port1.on('message', (e) => {
        const { id, command, input } = e.data as { id: number; command: string; input: { decoders?: boolean } };
        const answer = (output: unknown): void => port1.postMessage({ id, response: JSON.stringify({ ok: true, output }) });
        const slowly = (of: string, output: unknown): void => {
          const k = asked[of]!;
          k.total += 1;
          k.under += 1;
          k.most = Math.max(k.most, k.under);
          setTimeout(() => {
            k.under -= 1;
            answer(output);
          }, slow);
        };
        if (command === 'waveform.get') slowly(input.decoders === false ? 'minimap' : 'live', said.wave);
        else if (command === 'device.list') slowly('devices', said.devices);
        else answer(command === 'session.get' ? said.session : {});
      });
      port1.start();
      BrowserWindow.getAllWindows()[0]!.webContents.postMessage('logica:engine-port', { launchedAt: Date.now() }, [port2]);
      port1.postMessage({ event: { event: 'state.changed' } });
      const capture = said.session.captures[0]!;
      let samples = capture.sampleCount;
      const grow = setInterval(() => {
        samples += 1000;
        port1.postMessage({ event: { event: 'capture.progress', capture: capture.id, samples, fraction: null } });
      }, 50);
      BrowserWindow.getAllWindows()[0]!.once('closed', () => clearInterval(grow));
    },
    { said, slow: SLOW_MS },
  );
}

const asked = (app: ElectronApplication): Promise<Kinds> => app.evaluate(() => (globalThis as unknown as { __asked: Kinds }).__asked);
const totals = async (app: ElectronApplication): Promise<number[]> => Object.values(await asked(app)).map((k) => k.total);

/** What a hidden or minimised window tells its page; under Playwright a page always counts as visible. */
const showPage = (page: Page, state: 'hidden' | 'visible'): Promise<void> =>
  page.evaluate((s) => {
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => s });
    document.dispatchEvent(new Event('visibilitychange'));
  }, state);

test('a slow engine is asked for one thing of a kind at a time, and for nothing while the window is hidden', async () => {
  test.setTimeout(120_000);
  const { app, page } = await start([fixture('captures/3_I2C_bus.demo')]);
  try {
    await expect(page.locator('.minimap')).toBeVisible();
    await page.getByRole('button', { name: 'Analyser: capture from a device' }).click();
    await standIn(app, page);
    await expect(page.locator('.live__time')).toBeVisible();

    // each is asked again once its answer is here, and never beside itself
    await expect.poll(async () => Math.min(...(await totals(app))), { timeout: 30_000 }).toBeGreaterThanOrEqual(3);
    for (const [kind, k] of Object.entries(await asked(app))) expect(k.most, kind).toBe(1);

    await showPage(page, 'hidden');
    // what was under way, and what was already asked for behind it
    await page.waitForTimeout(2 * SLOW_MS + 500);
    const hidden = await totals(app);
    await page.waitForTimeout(2 * SLOW_MS);
    expect(await totals(app)).toEqual(hidden);

    await showPage(page, 'visible');
    await expect.poll(async () => (await totals(app)).every((n, i) => n > hidden[i]!), { timeout: 15_000 }).toBe(true);
  } finally {
    await app.close();
  }
});
