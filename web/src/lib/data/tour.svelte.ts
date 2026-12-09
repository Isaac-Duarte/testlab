// The first-login tour (WP-16): shown once per person, on their first visit; "seen" is kept
// server-side (GET/PUT /api/me/tour) so it follows them across browsers. Help restarts it.
// Nothing here may block the app: every failure just means no tour.
import { api } from '#lib/api/client.js';

/** Set for this tab once the tour ends, in case saving "seen" failed. */
const SESSION_KEY = 'testlab-tour-done';

class TourStore {
	open = $state(false);
	step = $state(0);

	start() {
		this.step = 0;
		this.open = true;
	}

	/** On sign-in: start the tour if this person hasn't seen it. */
	async startIfNew() {
		try {
			if (sessionStorage.getItem(SESSION_KEY)) return;
		} catch {
			// no sessionStorage: ask the server
		}
		try {
			const s = await api.tour();
			if (!s.seen && !this.open) this.start();
		} catch {
			// labd unreachable or an older labd without the endpoint: no tour
		}
	}

	/** Finished or skipped: don't show it on its own again. */
	finish() {
		this.open = false;
		try {
			sessionStorage.setItem(SESSION_KEY, '1');
		} catch {
			// fine: the server keeps it
		}
		api.putTour({ seen: true }).catch(() => {});
	}
}

export const tour = new TourStore();
