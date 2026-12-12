// Shared clipboard copy helper with consistent success/error toast feedback.
import { toasts } from './toasts.svelte.js';

/** Copy `text` to the clipboard and show a consistent success or error toast. */
export async function copyToClipboard(text: string, label: string): Promise<boolean> {
	try {
		await navigator.clipboard.writeText(text);
		toasts.success(`${label} copied`);
		return true;
	} catch {
		toasts.error(
			`Couldn’t copy ${label.toLowerCase()}`,
			'The browser blocked clipboard access.',
			'Select and copy the text manually.'
		);
		return false;
	}
}
