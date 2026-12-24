import { useLayoutEffect, useSyncExternalStore } from 'react';
import type { MouseEvent, SetStateAction } from 'react';

// A history traversal changes location before popstate. Keep React on the
// current page until the unsaved-changes guard accepts the navigation.
let currentSearch = location.search;
const publish = () => {
  currentSearch = location.search;
  window.dispatchEvent(new Event('console-navigation'));
};
const subscribe = (callback: () => void) => {
  window.addEventListener('console-navigation', callback);
  return () => window.removeEventListener('console-navigation', callback);
};
const snapshot = () => currentSearch;
const positions = new Map<string, number>();
let restorePosition = false;

const historyIndex = (): number => history.state?.consoleIndex ?? 0;
let guard: { url: string; index: number; confirm: () => boolean } | undefined;

export function useUnsavedChanges(dirty: boolean) {
  useLayoutEffect(() => {
    if (!dirty) return;
    const url = location.href;
    const index = historyIndex();
    const confirm = () => window.confirm('还有未保存的更改。离开将放弃这些更改，确定离开吗？');
    const unload = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = true;
    };
    guard = { url, index, confirm };
    window.addEventListener('beforeunload', unload);
    return () => {
      guard = undefined;
      window.removeEventListener('beforeunload', unload);
    };
  }, [dirty]);
}

export function goTo(href: string, replace = false) {
  const url = new URL(href, location.href);
  if (url.origin !== location.origin || url.pathname !== location.pathname) return;
  if (url.href === location.href || (guard && !guard.confirm())) return;
  positions.set(location.search, window.scrollY);
  const consoleIndex = historyIndex() + (replace ? 0 : 1);
  history[replace ? 'replaceState' : 'pushState']({ consoleIndex }, '', url);
  restorePosition = false;
  publish();
}

export function useQueryState(
  key: string,
  fallback: string,
  replace = true,
): [string, (value: SetStateAction<string>) => void] {
  const search = useSyncExternalStore(subscribe, snapshot);
  const value = new URLSearchParams(search).get(key) ?? fallback;
  return [
    value,
    (next) => {
      const params = new URLSearchParams(location.search);
      const resolved = typeof next === 'function' ? next(params.get(key) ?? fallback) : next;
      if (resolved === fallback) params.delete(key);
      else params.set(key, resolved);
      goTo(`?${params}`, replace);
    },
  ];
}

export function useQueryNumber(
  key: string,
  fallback: number,
): [number, (value: SetStateAction<number>) => void] {
  const [raw, setRaw] = useQueryState(key, String(fallback), false);
  const parsed = Number(raw);
  const value = Number.isInteger(parsed) && parsed > 0 ? parsed : fallback;
  return [value, (next) => setRaw(String(typeof next === 'function' ? next(value) : next))];
}

export function useConsoleNavigation() {
  const search = useSyncExternalStore(subscribe, snapshot);
  const params = new URLSearchParams(search);
  const pageKey = [
    params.get('view'),
    params.get('account'),
    params.get('tab'),
    params.get('section'),
  ].join(':');
  useLayoutEffect(() => {
    const back = () => {
      if (guard && guard.url !== location.href && !guard.confirm()) {
        // Restore the original history entry without losing the forward stack.
        const delta = guard.index - historyIndex();
        if (delta) history.go(delta);
        else history.replaceState(history.state, '', guard.url);
        return;
      }
      restorePosition = true;
      publish();
    };
    window.addEventListener('popstate', back);
    return () => window.removeEventListener('popstate', back);
  }, []);
  useLayoutEffect(() => {
    if (restorePosition) {
      window.scrollTo(0, positions.get(location.search) ?? 0);
      restorePosition = false;
      return;
    }
    const target = location.hash.startsWith('#account-')
      ? document.getElementById(location.hash.slice(1))
      : null;
    if (target) {
      target.focus({ preventScroll: true });
      target.scrollIntoView({ block: 'center' });
    } else {
      document.getElementById('main')?.focus({ preventScroll: true });
      window.scrollTo(0, 0);
    }
  }, [pageKey]);
  const navigate = (event: MouseEvent<HTMLElement>) => {
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey
    )
      return;
    const link = (event.target as Element).closest<HTMLAnchorElement>('a[href]');
    if (!link || link.target || link.hasAttribute('download')) return;
    const url = new URL(link.href);
    if (
      url.origin !== location.origin ||
      url.pathname !== location.pathname ||
      !url.searchParams.has('view')
    )
      return;
    event.preventDefault();
    if (url.href !== location.href) goTo(url.href);
  };
  return { search, navigate };
}
