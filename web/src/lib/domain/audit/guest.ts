import { str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

const UNLOCK_METHOD_LABELS: Record<string, string> = {
	already_unlocked: 'Already unlocked',
	tscon: 'Reattached console session',
	loginctl: 'Unlocked session',
	send_key: 'Console sign-in'
};

const MOUSE_ACTION_LABELS: Record<string, string> = {
	click: 'Click',
	double_click: 'Double-click',
	right_click: 'Right-click',
	middle_click: 'Middle-click',
	move: 'Move',
	drag: 'Drag',
	scroll: 'Scroll'
};

export function describeGuestAudit({ entry: a, detail: d, name }: AuditContext): AuditLine | null {
	switch (a.action) {
		case 'machine.exec':
			return {
				what: 'Ran a guest command',
				on: name,
				details: [
					str(d.command),
					typeof d.exit_code === 'number' ? `exit ${String(d.exit_code)}` : ''
				]
					.filter(Boolean)
					.join(' — '),
				group: 'machines',
				tone: typeof d.exit_code === 'number' && d.exit_code !== 0 ? 'err' : 'neutral'
			};
		case 'machine.file_push':
			return {
				what: 'Pushed a file into the guest',
				on: name,
				details: str(d.path),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.file_pull':
			return {
				what: 'Pulled a file from the guest',
				on: name,
				details: str(d.path),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.unlock': {
			const method = UNLOCK_METHOD_LABELS[str(d.method)] ?? str(d.method);
			return {
				what: d.unlocked === false ? 'Tried to unlock the desktop' : 'Unlocked the desktop',
				on: name,
				details: [method, d.unlocked === false ? 'still locked' : ''].filter(Boolean).join('; '),
				group: 'machines',
				tone: d.unlocked === false ? 'err' : 'neutral'
			};
		}
		case 'machine.send_keys': {
			const parts: string[] = [];
			if (typeof d.key_count === 'number' && d.key_count > 0)
				parts.push(`${d.key_count} ${d.key_count === 1 ? 'key' : 'keys'}`);
			if (typeof d.text_len === 'number' && d.text_len > 0)
				parts.push(`${d.text_len} ${d.text_len === 1 ? 'character' : 'characters'}`);
			if (parts.length === 0 && typeof d.events_sent === 'number')
				parts.push(`${d.events_sent} ${d.events_sent === 1 ? 'event' : 'events'}`);
			return {
				what: 'Sent console keys',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.mouse': {
			const action = MOUSE_ACTION_LABELS[str(d.action)] ?? str(d.action);
			const coords = typeof d.x === 'number' && typeof d.y === 'number' ? `(${d.x}, ${d.y})` : '';
			return {
				what: 'Sent mouse input',
				on: name,
				details: [action, coords].filter(Boolean).join(' at '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.ui_tree': {
			const parts: string[] = [];
			if (typeof d.window_count === 'number')
				parts.push(`${d.window_count} ${d.window_count === 1 ? 'window' : 'windows'}`);
			if (typeof d.element_count === 'number')
				parts.push(`${d.element_count} ${d.element_count === 1 ? 'element' : 'elements'}`);
			if (d.truncated === true) parts.push('truncated');
			return {
				what: 'Inspected the UI tree',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.clipboard': {
			const what =
				d.action === 'set'
					? d.pasted
						? 'Pasted to the guest clipboard'
						: 'Wrote the guest clipboard'
					: d.action === 'get'
						? 'Read the guest clipboard'
						: 'Used the guest clipboard';
			const details =
				typeof d.text_len === 'number'
					? `${d.text_len} ${d.text_len === 1 ? 'byte' : 'bytes'}`
					: '';
			return {
				what,
				on: name,
				details,
				group: 'machines',
				tone: 'neutral'
			};
		}
		default:
			return null;
	}
}
