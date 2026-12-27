// What the decoders read, under the waveform: one line while closed, a table of frames when open.
// A row's time brings that frame into view. The table reads a page of frames at a time and the
// next one when its end is scrolled to, so a decoder with a million frames opens as fast as one
// with ten; a filter narrows it to frames that contain a text or have a problem.
import { useCallback, useEffect, useRef, useState } from 'react';
import { CommandError, type Output } from '@logica/api';
import { Button, Icon } from '@logica/ui';
import { bridge, client } from '../bridge.ts';
import { count, int, tick, time } from '../format.ts';
import { jumpTo, setBottomOpen, useEventCount, useStore, type CaptureInfo } from '../store.ts';
import { growing, tableNeeds } from '../relevance.ts';
import { addPage, againLimit, type Paged } from '../pages.ts';
import { Splitter, useSize } from '../Splitter.tsx';
import { useNewest } from '../asking.ts';

type Frames = Output<'decoder.frames'>;
type Frame = Frames['frames'][number];
/** How many frames the table reads at once. */
const PAGE = 200;
/** How close to the end of the list, in pixels, the next page is read. */
const NEAR = 400;

export function Decoded({ capture }: { capture: CaptureInfo }) {
  const open = useStore((s) => s.bottomOpen);
  const height = useSize('bottom');
  const [chosen, setChosen] = useState<string | null>(null);
  const decoder = capture.decoders.find((d) => d.id === chosen) ?? capture.decoders[0];
  const capturing = growing(capture.state, [decoder]);
  /** The frames read so far, how many match in all, and where the next page starts (null: none). */
  const [data, setData] = useState<(Paged<Frame> & { of: string }) | null>(null);
  const shown = useRef(data);
  shown.current = data;
  const [failed, setFailed] = useState<string | null>(null);
  const [text, setText] = useState('');
  const [asked, setAsked] = useState('');
  const [problems, setProblems] = useState(false);
  const [more, setMore] = useState(false);
  /** Counts the lists read from their start: a page that arrives for an older list is dropped. */
  const list = useRef(0);
  const body = useRef<HTMLDivElement>(null);
  const filtered = asked !== '' || problems;
  // a filter reads every frame there is: seldom while a capture adds to them all the time (#396)
  const changes = useEventCount((e) => tableNeeds(e, capture.id, decoder?.id ?? null), !capturing ? 250 : filtered ? 5000 : 1000);

  // the filter is asked for when the typing pauses
  useEffect(() => {
    const t = window.setTimeout(() => setAsked(text.trim()), 250);
    return () => window.clearTimeout(t);
  }, [text]);

  /** Which list this is: another decoder or filter starts at a page again. */
  const of = decoder ? JSON.stringify([capture.id, decoder.id, asked, problems]) : null;
  const wanted = useRef(of);
  wanted.current = of;

  const read = useCallback(
    async (cursor: number | null) => {
      if (!decoder || of === null) return;
      const mine = cursor === null ? ++list.current : list.current;
      /** Another list was asked for, or this one from its start. */
      const old = () => mine !== list.current || of !== wanted.current;
      const limit = cursor === null && shown.current?.of === of ? againLimit(shown.current.frames.length, PAGE) : PAGE;
      const input = { capture: capture.id, decoder: decoder.id, limit, ...(asked ? { text: asked } : {}), ...(problems ? { problems: true } : {}) };
      if (cursor !== null) setMore(true);
      await client
        .run('decoder.frames', cursor === null ? input : { ...input, cursor })
        .then((f) => {
          if (old()) return;
          setData((had) => addPage(had, cursor, { of, frames: f.frames, total: f.total, next: f.nextCursor ?? null }));
          setFailed(null);
        })
        .catch((e: unknown) => {
          if (old()) return;
          const message = e instanceof CommandError ? e.message : String(e);
          setFailed(message);
          bridge().log('warn', `decoder.frames failed: ${message}`);
        })
        .finally(() => {
          if (mine === list.current) setMore(false);
        });
    },
    [capture.id, decoder, of, asked, problems],
  );
  // one read from the start at a time: a slow answer is waited for, not asked for again
  const reload = useNewest<null>(() => (open ? read(null) : Promise.resolve()));

  // from the start again when the decoder, its frames or the filter change
  useEffect(() => {
    if (!open || !decoder) {
      list.current++;
      setData(null);
      return;
    }
    reload(null);
    // only what is listed here asks again. While a capture runs its frames change all the time, and
    // the events say so, at their pace
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, capture.id, decoder?.id, capturing ? null : decoder?.frames, changes, asked, problems]);

  const next = data?.next ?? null;
  const readOn = () => {
    // not while the table still shows the list of another filter
    if (next !== null && !more && data?.of === of) void read(next);
  };
  // the next page when the end of the list comes near, also when a page does not fill the panel
  const nearEnd = (el: HTMLElement) => el.scrollHeight - el.scrollTop - el.clientHeight < NEAR;
  useEffect(() => {
    if (body.current && nearEnd(body.current)) readOn();
    // after every page: `data` is what changed
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, height]);

  const summary = capture.decoders.length
    ? capture.decoders.map((d) => `${d.config.name} ${count(d.frames, 'frame')}`).join(' · ')
    : 'No decoders yet. "Decoders" in the toolbar looks for UART, I2C, SPI and more in the signals and lists what it found, for you to add.';
  const rate = capture.sampleRateHz;

  return (
    <section className="decoded" data-open={open || undefined} aria-label="Decoded data" style={open ? { height } : undefined}>
      {open && <Splitter panel="bottom" edge="top" />}
      <div className="decoded__head">
        <b>Decoded</b>
        {open && capture.decoders.length > 1 ? (
          <div className="decoded__tabs" role="group" aria-label="Decoder">
            {capture.decoders.map((d) => (
              <button key={d.id} aria-pressed={d.id === decoder?.id} className="decoded__tab" onClick={() => setChosen(d.id)}>
                {d.config.name}
              </button>
            ))}
          </div>
        ) : (
          <span className="decoded__summary">{open && decoder ? `${decoder.config.name} · ${count(decoder.frames, 'frame')}` : summary}</span>
        )}
        <span className="grow" />
        {open && decoder && (
          <>
            <input
              className="lg-input lg-input--text decoded__filter"
              type="search"
              aria-label="Only frames containing"
              placeholder="Only frames containing…"
              value={text}
              onChange={(e) => setText(e.target.value)}
            />
            <button className="decoded__tab" aria-pressed={problems} onClick={() => setProblems(!problems)}>
              Only frames with a problem
            </button>
          </>
        )}
        {capture.decoders.length > 0 && (
          <Button size="sm" variant="quiet" icon={open ? 'chevronDown' : 'chevronUp'} onPress={() => setBottomOpen(!open)}>
            {open ? 'Close' : 'Show the table'}
          </Button>
        )}
      </div>
      {open && decoder && (
        <div className="decoded__body" ref={body} onScroll={(e) => nearEnd(e.currentTarget) && readOn()}>
          {failed ? (
            <p className="decoded__note" role="alert">
              The frames could not be read: {failed}
            </p>
          ) : !data ? (
            <p className="decoded__note" role="status">
              Reading the frames…
            </p>
          ) : data.frames.length === 0 ? (
            <p className="decoded__note" role="status">
              {filtered ? 'No frame matches the filter.' : 'This decoder found no frames. Its channels or settings may not fit the signals.'}
            </p>
          ) : (
            <table className="table">
              <thead>
                <tr>
                  <th scope="col">Time</th>
                  <th scope="col" className="num">
                    Length
                  </th>
                  <th scope="col">Kind</th>
                  <th scope="col">Value</th>
                  <th scope="col">What it means</th>
                </tr>
              </thead>
              <tbody>
                {data.frames.map((f, i) => (
                  <tr key={`${f.start}:${f.lane}:${i}`} data-problem={f.problems.length ? true : undefined}>
                    <td>
                      <button className="table__link" onClick={() => jumpTo(capture, f.start, f.end)}>
                        {tick(f.start / rate, 1 / rate)}
                      </button>
                    </td>
                    <td className="num">{time((f.end - f.start) / rate)}</td>
                    <td>{f.kind}</td>
                    <td className="mono">{f.label}</td>
                    <td>
                      {f.problems.length > 0 && (
                        <span className="table__problem">
                          <Icon name="warn" size={13} /> {f.problems.map((p) => p.message).join(' ')}{' '}
                        </span>
                      )}
                      {f.detail}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
          {data && data.frames.length > 0 && (filtered || next !== null) && (
            <p className="decoded__note">
              <span role="status">
                {next !== null
                  ? `${int(data.frames.length)} of ${int(data.total)} ${filtered ? 'matching ' : ''}frames so far; the rest follows as you scroll. `
                  : `${int(data.total)} matching frame${data.total === 1 ? '' : 's'}.`}
              </span>
              {next !== null && (
                <Button size="sm" variant="quiet" isDisabled={more} onPress={readOn}>
                  Show more
                </Button>
              )}
            </p>
          )}
        </div>
      )}
    </section>
  );
}
