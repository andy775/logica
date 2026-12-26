// How the window asks the engine for what it draws: one read of a kind at a time, and none while
// nobody can see the answer. Every read takes the engine's time from a running capture (#396).
import { useCallback, useEffect, useRef, useSyncExternalStore } from 'react';
import { newest, type Newest } from './newest.ts';

/** `newest` for as long as the component is there: asks for the newest thing, one read at a time. */
export function useNewest<T>(read: (t: T, superseded: () => boolean) => Promise<void>): (t: T) => void {
  const fn = useRef(read);
  fn.current = read;
  const reader = useRef<Newest<T> | null>(null);
  useEffect(() => {
    const n = newest<T>((t, superseded) => fn.current(t, superseded));
    reader.current = n;
    return () => {
      n.stop();
      reader.current = null;
    };
  }, []);
  return useCallback((t: T) => reader.current?.ask(t), []);
}

const watchShown = (changed: () => void): (() => void) => {
  document.addEventListener('visibilitychange', changed);
  return () => document.removeEventListener('visibilitychange', changed);
};

/** Whether the window can be seen: not while it is minimised, hidden or wholly covered. */
export const useShown = (): boolean => useSyncExternalStore(watchShown, () => document.visibilityState === 'visible');
