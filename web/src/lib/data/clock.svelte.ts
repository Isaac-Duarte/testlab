// A coarse clock for countdowns ("Stops in 25 min if idle"): ticks every 30 s while
// anything reads it, so labels move on without a refetch.
import { createSubscriber } from 'svelte/reactivity';

const TICK_MS = 30_000;

class Clock {
	#subscribe = createSubscriber((update) => {
		const t = setInterval(update, TICK_MS);
		return () => clearInterval(t);
	});

	get now(): Date {
		this.#subscribe();
		return new Date();
	}
}

export const clock = new Clock();
