const FOCUSABLE =
	'button:not([disabled]), a[href], input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

export interface DialogFocusOptions {
	onEscape?: () => void;
}

/**
 * Focus trap and focus restoration action for modal / alertdialog overlays that cannot
 * mount inside Bits UI's `<Dialog>` portal (e.g. full-window console overlays).
 */
export function dialogFocus(node: HTMLElement, opts?: DialogFocusOptions) {
	let currentOpts = opts;
	const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;

	function focusables() {
		return Array.from(node.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
			(el) => el.offsetParent !== null
		);
	}

	const initial =
		node.querySelector<HTMLElement>('.btn-pri:not([disabled])') ?? focusables()[0] ?? node;
	initial.focus();

	function onKeydown(e: KeyboardEvent) {
		if (e.key === 'Escape' && !e.defaultPrevented && currentOpts?.onEscape) {
			e.preventDefault();
			currentOpts.onEscape();
			return;
		}
		if (e.key !== 'Tab') return;
		const items = focusables();
		if (items.length === 0) {
			e.preventDefault();
			node.focus();
			return;
		}
		const first = items[0]!;
		const last = items[items.length - 1]!;
		const active = document.activeElement;
		if (e.shiftKey) {
			if (active === first || !node.contains(active)) {
				e.preventDefault();
				last.focus();
			}
		} else if (active === last || !node.contains(active)) {
			e.preventDefault();
			first.focus();
		}
	}

	window.addEventListener('keydown', onKeydown);
	return {
		update(nextOpts?: DialogFocusOptions) {
			currentOpts = nextOpts;
		},
		destroy() {
			window.removeEventListener('keydown', onKeydown);
			if (
				prev &&
				prev.isConnected &&
				(document.activeElement === document.body || node.contains(document.activeElement))
			) {
				prev.focus();
			}
		}
	};
}
