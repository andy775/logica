// Decoders on decoders (ADR 0015, docs/development/ui.md): which stacked protocols can read each
// decoder of a capture, and whether its data reads as them. The engine answers that
// (`decoder.stacks`); it is asked again when what a decoder decoded has changed. A stacked decoder
// is added from the decoder it reads, never by this file on its own.
import { useEffect, useRef, useState } from 'react';
import { client } from '../bridge.ts';
import { inspect, run, type CaptureInfo } from '../store.ts';
import { askIn, stacksKey, stacksSet, type StackOption, type StacksAnswer } from '../stackoptions.ts';
import { useNewest } from '../asking.ts';
import { growing } from '../relevance.ts';

export { suggested, type StackOption } from '../stackoptions.ts';

/** The stacked protocols that can read each decoder of the capture, by the decoder's id. */
export function useStacks(capture: CaptureInfo): Record<string, StackOption[]> {
  /** The answers, by capture and decoder: two captures can have decoders of the same id. */
  const [known, setKnown] = useState<Record<string, StacksAnswer>>({});
  const newest = useRef(known);
  const capturing = growing(capture.state, capture.decoders);
  const asks = capture.decoders.map((d) => ({
    of: `${capture.id}/${d.id}`,
    decoder: d.id,
    key: stacksKey(d, capture.decoders),
    set: stacksSet(d),
  }));
  const all = JSON.stringify(asks);
  // one question at a time: an answer that takes long is not asked for again meanwhile
  const ask = useNewest<{ capture: string; capturing: boolean; asks: typeof asks }>(async (q) => {
    for (const { of, decoder, key, set } of q.asks) {
      // what was asked for while the last answer was on its way may have it by now
      const ms = askIn(newest.current[of], key, set, q.capturing, Date.now());
      if (ms === null || (q.capturing && ms > 0)) continue;
      const stacks = await client.run('decoder.stacks', { capture: q.capture, decoder }).then(
        (r) => r.stacks,
        // the decoder went while the question was on its way: it has no options
        () => [],
      );
      newest.current = { ...newest.current, [of]: { key, set, at: Date.now(), stacks } };
    }
    setKnown(newest.current);
  });
  useEffect(() => {
    const due = asks.map((a) => askIn(known[a.of], a.key, a.set, capturing, Date.now())).filter((ms) => ms !== null);
    if (!due.length) return;
    const timer = setTimeout(() => ask({ capture: capture.id, capturing, asks }), Math.min(...due));
    return () => clearTimeout(timer);
    // `all` stands for the decoders: it changes exactly when an answer is out of date
  }, [all, capturing, known, ask]);
  return Object.fromEntries(asks.map((a) => [a.decoder, known[a.of]?.stacks ?? []]));
}

/** Adds the stacked decoder an option describes on the decoder it was found in, and opens it. */
export async function addStack(capture: string, decoder: string, o: StackOption): Promise<void> {
  const r = await run('decoder.add', { capture, protocol: o.protocol, input: decoder, settings: o.settings });
  if (r) inspect({ kind: 'decoder', id: r.decoder.id });
}
