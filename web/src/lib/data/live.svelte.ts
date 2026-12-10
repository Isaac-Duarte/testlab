// Live updates: one EventSource on /api/events that patches the query caches.
// Reconnects with backoff; after any gap it resyncs (we may have missed events).
// After 2 consecutive EventSource errors, probes /api/me so an expired Cloudflare Access
// session stops reconnecting and surfaces the sign-in screen instead of spinning forever.
import type { QueryClient } from '@tanstack/svelte-query';
import { api, isUnauthenticated } from '#lib/api/client.js';
import { applyEvent, parseEvent } from './apply-event.js';
import { jobs } from './jobs.svelte.js';

export type LiveStatus = 'connecting' | 'live' | 'reconnecting' | 'expired';

const MAX_BACKOFF_MS = 30_000;
const PROBE_AFTER_ERRORS = 2;

class Live {
	status = $state<LiveStatus>('connecting');
	/** Machines deleted while this tab was open (detail pages say so instead of erroring). */
	deleted = $state<Record<string, true>>({});

	#qc: QueryClient | undefined;
	#es: EventSource | undefined;
	#attempt = 0;
	#consecutiveErrors = 0;
	#everConnected = false;
	#probing = false;
	#timer: ReturnType<typeof setTimeout> | undefined;
	#onOnline = () => this.#reconnectNow();
	#onVisible = () => {
		if (document.visibilityState === 'visible' && this.status !== 'live') this.#reconnectNow();
	};

	start(qc: QueryClient) {
		if (this.#qc) return;
		this.#qc = qc;
		this.status = 'connecting';
		this.#attempt = 0;
		this.#consecutiveErrors = 0;
		this.#everConnected = false;
		this.#probing = false;
		void jobs.load();
		window.addEventListener('online', this.#onOnline);
		document.addEventListener('visibilitychange', this.#onVisible);
		this.#connect();
	}

	stop() {
		clearTimeout(this.#timer);
		this.#es?.close();
		this.#es = undefined;
		window.removeEventListener('online', this.#onOnline);
		document.removeEventListener('visibilitychange', this.#onVisible);
		this.#qc = undefined;
		this.#attempt = 0;
		this.#consecutiveErrors = 0;
		this.#everConnected = false;
		this.#probing = false;
		if (this.status !== 'expired') this.status = 'connecting';
	}

	#connect() {
		if (!this.#qc || this.status === 'expired') return;
		this.#es?.close();
		const es = new EventSource('/api/events');
		this.#es = es;
		es.onopen = () => {
			const gap = this.#everConnected;
			this.#everConnected = true;
			this.#attempt = 0;
			this.#consecutiveErrors = 0;
			this.status = 'live';
			// Anything could have changed while we weren't listening.
			if (gap) this.#resync();
		};
		es.onmessage = (msg) => {
			if (typeof msg.data !== 'string') return;
			const ev = parseEvent(msg.data);
			if (!ev || !this.#qc) return;
			applyEvent(this.#qc, ev, {
				job: (j) => jobs.upsert(j),
				machineDeleted: (id) => (this.deleted[id] = true),
				resync: () => void jobs.load()
			});
		};
		es.onerror = () => {
			// EventSource retries by itself on network errors but gives up on HTTP errors;
			// take over so both cases back off the same way.
			es.close();
			if (this.#es !== es) return;
			this.#consecutiveErrors += 1;
			this.status = this.#everConnected ? 'reconnecting' : 'connecting';
			if (this.#consecutiveErrors >= PROBE_AFTER_ERRORS) {
				void this.#probeSession();
				return;
			}
			this.#scheduleReconnect();
		};
	}

	async #probeSession() {
		const qc = this.#qc;
		if (!qc || this.#probing || this.status === 'expired') return;
		this.#probing = true;
		try {
			await api.me();
			if (this.#qc !== qc) return;
			this.#scheduleReconnect();
		} catch (err) {
			if (this.#qc !== qc) return;
			if (isUnauthenticated(err)) {
				clearTimeout(this.#timer);
				this.#es?.close();
				this.#es = undefined;
				this.status = 'expired';
				return;
			}
			this.#scheduleReconnect();
		} finally {
			this.#probing = false;
		}
	}

	#scheduleReconnect() {
		if (!this.#qc || this.status === 'expired') return;
		const delay =
			Math.min(MAX_BACKOFF_MS, 1000 * 2 ** this.#attempt++) * (0.8 + Math.random() * 0.4);
		clearTimeout(this.#timer);
		this.#timer = setTimeout(() => this.#connect(), delay);
	}

	#reconnectNow() {
		if (!this.#qc || this.status === 'live' || this.status === 'expired' || this.#probing) return;
		clearTimeout(this.#timer);
		this.#attempt = 0;
		this.#connect();
	}

	#resync() {
		void this.#qc?.invalidateQueries();
		void jobs.load();
	}
}

export const live = new Live();
