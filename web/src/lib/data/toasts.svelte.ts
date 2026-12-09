// Toasts: bottom-right, newest on top, at most three shown. Success fades after 6 s;
// job progress and errors stay until dismissed (Components page, "Job toast").
export interface ToastAction {
	label: string;
	run: () => void;
}

export interface Toast {
	id: number;
	kind: 'job' | 'success' | 'error' | 'info';
	title: string;
	body?: string;
	hint?: string;
	/** For kind 'job': progress comes live from the jobs store. */
	jobId?: string;
	actions?: ToastAction[];
}

const SUCCESS_MS = 6000;
export const MAX_TOASTS = 3;

class Toasts {
	list = $state<Toast[]>([]);
	#next = 1;
	#timers = new Map<number, ReturnType<typeof setTimeout>>();

	/** Newest first, at most three. */
	get visible(): Toast[] {
		return this.list.slice(-MAX_TOASTS).reverse();
	}

	push(t: Omit<Toast, 'id'>): number {
		const id = this.#next++;
		this.list = [...this.list, { ...t, id }];
		this.#arm(id, t.kind);
		return id;
	}

	update(id: number, patch: Partial<Omit<Toast, 'id'>>) {
		let kind: Toast['kind'] | undefined;
		this.list = this.list.map((t) => {
			if (t.id !== id) return t;
			kind = patch.kind ?? t.kind;
			return { ...t, ...patch };
		});
		if (patch.kind && kind) this.#arm(id, kind);
	}

	dismiss(id: number) {
		clearTimeout(this.#timers.get(id));
		this.#timers.delete(id);
		this.list = this.list.filter((t) => t.id !== id);
	}

	success(title: string, body?: string, actions?: ToastAction[]) {
		return this.push({ kind: 'success', title, body, actions });
	}

	error(
		title: string,
		body: string | undefined,
		hint: string | undefined,
		actions?: ToastAction[]
	) {
		return this.push({ kind: 'error', title, body, hint, actions });
	}

	#arm(id: number, kind: Toast['kind']) {
		clearTimeout(this.#timers.get(id));
		if (kind === 'success' || kind === 'info')
			this.#timers.set(
				id,
				setTimeout(() => this.dismiss(id), SUCCESS_MS)
			);
	}
}

export const toasts = new Toasts();
