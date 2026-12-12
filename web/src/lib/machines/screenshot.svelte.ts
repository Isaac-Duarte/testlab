// Live VM screenshot fetcher with off-screen Image double-buffering, object-URL
// cleanup, visibility-aware polling, and optional IntersectionObserver pausing.
import { untrack } from 'svelte';

export interface LiveScreenshotOptions {
	/** Machine id to capture `/api/machines/{id}/screenshot` for. */
	machineId: () => string;
	/** Whether live capture should currently be active. */
	enabled: () => boolean;
	/** Refresh interval in milliseconds while visible (default 15_000). */
	intervalMs?: number;
	/** Optional container to observe; polling pauses while scrolled off-screen. */
	element?: () => HTMLElement | undefined;
}

export interface LiveScreenshot {
	readonly url: string | null;
	readonly refreshing: boolean;
	refresh: () => void;
}

function preloadImage(url: string, signal: AbortSignal): Promise<boolean> {
	return new Promise((resolve) => {
		if (signal.aborted) {
			resolve(false);
			return;
		}
		const img = new Image();
		const finish = (ok: boolean) => {
			signal.removeEventListener('abort', onAbort);
			img.onload = null;
			img.onerror = null;
			resolve(ok);
		};
		const onAbort = () => finish(false);
		signal.addEventListener('abort', onAbort, { once: true });
		img.onload = () => finish(true);
		img.onerror = () => finish(false);
		img.src = url;
	});
}

export function createLiveScreenshot(opts: LiveScreenshotOptions): LiveScreenshot {
	const intervalMs = opts.intervalMs ?? 15_000;
	let url = $state<string | null>(null);
	let refreshing = $state(false);
	let triggerFn: (() => void) | null = null;

	$effect(() => {
		const id = opts.machineId();
		const active = opts.enabled();
		const el = opts.element?.();
		if (!active || !id) return;

		let inflight: AbortController | null = null;
		let disposed = false;
		let inView = !el || typeof IntersectionObserver === 'undefined';

		function clearUrl() {
			const prev = untrack(() => url);
			url = null;
			if (prev) URL.revokeObjectURL(prev);
		}

		async function load() {
			if (disposed) return;
			inflight?.abort();
			const ctrl = new AbortController();
			inflight = ctrl;
			refreshing = true;
			try {
				const res = await fetch(`/api/machines/${encodeURIComponent(id)}/screenshot?preview=true`, {
					cache: 'no-store',
					signal: ctrl.signal
				});
				if (!res.ok) {
					if (!disposed && !ctrl.signal.aborted) clearUrl();
					return;
				}
				const blob = await res.blob();
				if (disposed || ctrl.signal.aborted) return;
				const nextUrl = URL.createObjectURL(blob);
				const loaded = await preloadImage(nextUrl, ctrl.signal);
				if (!loaded || disposed || ctrl.signal.aborted) {
					URL.revokeObjectURL(nextUrl);
					return;
				}
				const prev = untrack(() => url);
				url = nextUrl;
				if (prev) URL.revokeObjectURL(prev);
			} catch {
				// Aborted or unreachable: fall back cleanly to placeholder on real error.
				if (!disposed && !ctrl.signal.aborted) clearUrl();
			} finally {
				if (inflight === ctrl) {
					inflight = null;
					refreshing = false;
				}
			}
		}

		const trigger = () => void load();
		const canPoll = () => document.visibilityState === 'visible' && inView;
		triggerFn = trigger;

		let observer: IntersectionObserver | null = null;
		if (el && typeof IntersectionObserver !== 'undefined') {
			observer = new IntersectionObserver((entries) => {
				const visible = entries.some((e) => e.isIntersecting);
				const becameVisible = visible && !inView;
				inView = visible;
				if (becameVisible && document.visibilityState === 'visible') trigger();
			});
			observer.observe(el);
		} else if (document.visibilityState === 'visible') {
			trigger();
		}

		const timer = setInterval(() => {
			if (canPoll()) trigger();
		}, intervalMs);

		const onVisibility = () => {
			if (canPoll()) trigger();
		};
		document.addEventListener('visibilitychange', onVisibility);

		return () => {
			disposed = true;
			triggerFn = null;
			observer?.disconnect();
			clearInterval(timer);
			document.removeEventListener('visibilitychange', onVisibility);
			inflight?.abort();
			inflight = null;
			refreshing = false;
			clearUrl();
		};
	});

	return {
		get url() {
			return url;
		},
		get refreshing() {
			return refreshing;
		},
		refresh() {
			triggerFn?.();
		}
	};
}
