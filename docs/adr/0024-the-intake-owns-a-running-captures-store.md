# ADR 0024: The intake owns a running capture's store

Status: accepted (issue #396)

Amends [ADR 0004](0004-chunked-transition-storage.md) (one writer, many readers) and
[ADR 0018](0018-bounded-live-capture.md) (guard, ring captures).

## Context

The engine has one lock. Taking in a device's data needed it, so a command longer than the queue
holds (0.27 s at 250 MB/s) made the analyser's memory fill and then cost samples (#396). Shorter
commands and more time for the intake (#398) made that rarer. The rule is that no command costs
samples, however long it takes.

## Decision

- While a capture runs, one thread of the engine owns its `CaptureStore` and is the only writer. It
  never takes the engine's lock.
- Readers get views: a `CaptureStore` that refuses writes and never changes. Chunk tables and the
  open chunk are shared; the writer copies what a view still holds before it changes it.
- The cache's lock is never held during disk access. While data is added only the writer writes
  chunks out; a reader hands on what it pushes out.
- The engine learns of begin, notes, trigger, failure and end as messages in order, and gets the
  store back at the end.
- The guard is checked by the intake, against one count for the whole engine.
- A ring capture's oldest chunks leave the engine's view first and the store second. A command that
  still reads them when they have to go ends with an error that says why; the capture stays within
  its size.
- `decoder.add` on a running capture answers at once and shows its progress.
- `core` still starts no threads and does no I/O of its own.

Steps 1 to 4 of the plan in #396 (views, the intake and its thread) come before Logica 0.3.0. Until
the later steps are in, a ring capture grows past its size while a command runs, and `decoder.add`
answers when it has decoded what is there. Neither costs samples.

## Alternatives

- A larger queue covers seconds, not minutes.
- Long commands in pieces: every new command has to remember it.
- Snapshots taken under the lock, with the intake still waiting for it: most of the work, without
  the rule.
- A finer lock on the store: readers would hold up the writer again.

## Consequences

- A command sees one state of the capture, some 10 ms old at most when it starts, and not what
  arrives while it runs.
- Decoders can be behind the samples.
- Memory grows by a copy of the open chunk for each busy channel (2 MiB at most) while a view is
  held. The guard counts it.
- A view from before a channel was cut back finds nothing in the cache any more: it reads its chunks
  from the file or says that they are gone, and never gets other data.
- A disk or computer slower than the data still costs samples.
- `.lacap` and existing fields of the command API do not change.
