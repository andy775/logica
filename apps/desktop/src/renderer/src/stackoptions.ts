// Which stacked decoders a decoder is offered (ADR 0015): when the engine has to be asked again,
// and which of its answers the window shows without being asked. No window code here, so it is
// tested on its own; workbench/stacks.ts asks the engine.
import type { Output } from '@logica/api';

export type StackOption = Output<'decoder.stacks'>['stacks'][number];
/** A decoder as far as the question depends on it. */
export interface StackedOn {
  id: string;
  frames: number;
  packets: number;
  config: { protocol: string; roles: unknown; settings: unknown; input?: string | null | undefined };
}

/**
 * What the answer for a decoder depends on: what it decoded, how it is set, and which decoders
 * read it. The same text means the engine need not be asked again.
 */
export function stacksKey(d: StackedOn, all: readonly StackedOn[]): string {
  const readers = all.filter((x) => x.config.input === d.id).map((x) => `${x.id}:${x.config.protocol}`);
  return JSON.stringify([d.id, d.frames, d.packets, d.config.protocol, d.config.roles, d.config.settings, readers]);
}

/** What the person sets of a decoder, as against what it decoded: that answer is not waited for. */
export const stacksSet = (d: StackedOn): string => JSON.stringify([d.config.protocol, d.config.roles, d.config.settings]);

/** An answer: what it was given for (`stacksKey`, `stacksSet`) and when it came. */
export interface StacksAnswer {
  key: string;
  set: string;
  at: number;
  stacks: StackOption[];
}

/** How long a decode has to stay as it is before the engine is asked. */
export const SETTLE_MS = 300;
/** While a capture runs, its decoders read on all the time: the engine is asked this seldom then (#396). */
export const CAPTURING_MS = 5000;

/** In how many milliseconds the engine is to be asked about a decoder; null: the answer there is still holds. */
export function askIn(known: StacksAnswer | undefined, key: string, set: string, capturing: boolean, now: number): number | null {
  if (known?.key === key) return null;
  if (!capturing) return SETTLE_MS;
  // it does not settle while the capture runs, so nothing waits for that
  return known && known.set === set ? Math.max(0, known.at + CAPTURING_MS - now) : 0;
}

/** The options still to add that the data reads as: what the window offers without being asked. */
export const suggested = (options: readonly StackOption[] | undefined): StackOption[] => (options ?? []).filter((o) => o.found && !o.decoder);
