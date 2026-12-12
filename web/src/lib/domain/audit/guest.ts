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
	triple_click: 'Triple-click',
	mouse_down: 'Press',
	mouse_up: 'Release',
	move: 'Move',
	drag: 'Drag',
	scroll: 'Scroll'
};

const WAIT_KIND_LABELS: Record<string, string> = {
	screen_change: 'screen change',
	screen_settle: 'screen settle',
	ui_element: 'UI element',
	window: 'window',
	port: 'port',
	process: 'process'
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
		case 'machine.act': {
			const parts: string[] = [];
			if (typeof d.steps_executed === 'number' && typeof d.step_count === 'number') {
				parts.push(
					`${d.steps_executed} of ${d.step_count} ${d.step_count === 1 ? 'step' : 'steps'}`
				);
			} else if (typeof d.step_count === 'number') {
				parts.push(`${d.step_count} ${d.step_count === 1 ? 'step' : 'steps'}`);
			}
			if (typeof d.failed_step === 'number') parts.push(`failed at step ${d.failed_step}`);
			else if (d.settled === true) parts.push('settled');
			else if (d.settled === false) parts.push('not settled');
			return {
				what: 'Ran a guest action batch',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: typeof d.failed_step === 'number' ? 'err' : 'neutral'
			};
		}
		case 'machine.focus_window': {
			const filters: string[] = [];
			if (d.has_title_filter === true) filters.push('title filter');
			if (d.has_process_filter === true) filters.push('process filter');
			return {
				what: d.focused === false ? 'Couldn’t focus a guest window' : 'Focused a guest window',
				on: name,
				details: filters.join(', '),
				group: 'machines',
				tone: d.focused === false ? 'err' : 'neutral'
			};
		}
		case 'machine.release_inputs':
			return {
				what: 'Released stuck guest inputs',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.wait_for': {
			const kind = WAIT_KIND_LABELS[str(d.kind)] ?? str(d.kind);
			const elapsed = typeof d.elapsed_ms === 'number' ? `${d.elapsed_ms} ms` : '';
			return {
				what: d.matched === false ? 'Timed out waiting on guest' : 'Waited for guest state',
				on: name,
				details: [kind, elapsed].filter(Boolean).join(', '),
				group: 'machines',
				tone: d.matched === false ? 'err' : 'neutral'
			};
		}
		case 'machine.type_secret': {
			const parts = [
				str(d.secret_ref),
				d.submit_enter === true ? 'submitted with Enter' : ''
			].filter(Boolean);
			return {
				what: 'Typed a managed secret',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'admin'
			};
		}
		case 'machine.verify_runbook': {
			const parts = [
				str(d.runbook_slug),
				typeof d.exit_code === 'number' ? `exit ${String(d.exit_code)}` : ''
			].filter(Boolean);
			return {
				what: d.passed === false ? 'Verifier runbook failed' : 'Verified machine with runbook',
				on: name,
				details: parts.join(' — '),
				group: 'machines',
				tone: d.passed === false ? 'err' : 'ok'
			};
		}
		case 'machine.hitl.request':
			return {
				what: 'Requested human takeover',
				on: name,
				details: str(d.reason),
				group: 'machines',
				tone: 'admin'
			};
		case 'machine.hitl.takeover':
			return {
				what: 'Took over the console',
				on: name,
				details: str(d.operator) ? `By ${str(d.operator)}` : str(d.approval_id).slice(0, 8),
				group: 'machines',
				tone: 'admin'
			};
		case 'machine.hitl.resume': {
			const denied = d.status === 'denied';
			const parts = [
				str(d.resolved_by) ? `By ${str(d.resolved_by)}` : '',
				d.has_note === true ? 'with note' : ''
			].filter(Boolean);
			return {
				what: denied ? 'Denied and resumed automation' : 'Approved and resumed automation',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: denied ? 'err' : 'ok'
			};
		}
		default:
			return null;
	}
}
