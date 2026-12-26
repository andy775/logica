/**
 * A ring capture (ADR 0018): a Stream capture until stopped that keeps only its newest part, so it
 * can run on without filling memory or disk. The engine drops the oldest samples while it runs.
 */
export interface Keep {
  on: boolean;
  seconds: number;
  /** Each decoder starts at its first whole packet after the cut; off unless chosen. */
  whole?: boolean;
}

export const DEFAULT_KEEP: Keep = { on: false, seconds: 60 };

/** What `capture.start` gets: `keep` only for a Stream capture until stopped with keeping on. */
export function keepInput(mode: string, untilStopped: boolean, keep: Keep | undefined): { keep?: { seconds: number; wholePackets?: boolean } } {
  if (mode !== 'stream' || !untilStopped || !keep?.on || !(keep.seconds > 0) || !Number.isFinite(keep.seconds)) return {};
  return { keep: { seconds: keep.seconds, ...(keep.whole ? { wholePackets: true } : {}) } };
}

/** The note under the setting, saying what keeping means. */
export function keepText(seconds: number): string {
  return `Older samples are dropped while it runs, so only the newest ${seconds} s (and up to 0.2 s more) are kept and it can run for days. Times still count from the start.`;
}

export const WHOLE = 'Start at whole packets';
/** The note under that setting, before a capture and for a finished one. */
export const WHOLE_NOTE = 'The cut can fall in the middle of a packet. With this on, each decoder starts at its first whole packet after it. The samples before that are kept and shown dimmed.';

/** What a decoder of a ring capture says about where it starts (`DecoderSummary.start`). */
interface Started {
  channels: number[];
  start?: { at: number; certain: boolean; because: string } | null;
}

/** Up to which sample each channel is dimmed: where the first decoder that reads it starts. */
export function dimmedUntil(decoders: readonly Started[]): Map<number, number> {
  const until = new Map<number, number>();
  for (const d of decoders) {
    if (!d.start) continue;
    for (const c of d.channels) until.set(c, Math.min(until.get(c) ?? Infinity, d.start.at));
  }
  return until;
}
