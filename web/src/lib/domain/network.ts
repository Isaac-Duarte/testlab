// Network conditions (WP-15): words for a machine's condition, the same as labd's
// (lab-core network.rs `label` / `summary`), and the choices the portal offers.
import type { NetPreset } from '#lib/api/types/NetPreset.js';
import type { NetShaping } from '#lib/api/types/NetShaping.js';
import type { NetworkCondition } from '#lib/api/types/NetworkCondition.js';
import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';

export const NORMAL: NetworkCondition = { mode: 'normal' };

function rate(kbit: number): string {
	if (kbit >= 1000 && kbit % 100 === 0) {
		const m = kbit / 1000;
		return `${Number.isInteger(m) ? m.toFixed(0) : m.toFixed(1)} Mbit/s`;
	}
	return `${kbit} kbit/s`;
}

function pct(p: number): string {
	const r = Math.round(p * 10) / 10;
	return `${Number.isInteger(r) ? r.toFixed(0) : r.toFixed(1)}%`;
}

/** "300 ms ±20 ms, 5% loss, 2 Mbit/s". */
export function shapingSummary(s: NetShaping): string {
	const parts: string[] = [];
	if (s.delay_ms > 0)
		parts.push(s.jitter_ms > 0 ? `${s.delay_ms} ms ±${s.jitter_ms} ms` : `${s.delay_ms} ms`);
	if (s.loss_pct > 0) parts.push(`${pct(s.loss_pct)} loss`);
	if (s.rate_kbit !== null && s.rate_kbit !== undefined) parts.push(rate(s.rate_kbit));
	return parts.length ? parts.join(', ') : 'no changes';
}

/** The preset's name, or "Custom". */
export function slowName(c: NetworkCondition, presets: NetPreset[] = []): string {
	return presets.find((p) => p.id === c.preset)?.label ?? (c.preset ? c.preset : 'Custom');
}

/** "Slow WAN (300 ms ±20 ms, 2 Mbit/s)", "Isolated (lab1)", "Offline", "Normal". */
export function netLabel(c: NetworkCondition | undefined, presets: NetPreset[] = []): string {
	if (!c) return 'Normal';
	switch (c.mode) {
		case 'offline':
			return 'Offline';
		case 'isolated':
			return c.group ? `Isolated (${c.group})` : 'Isolated';
		case 'slow': {
			const name = slowName(c, presets);
			const s = c.shaping ?? presets.find((p) => p.id === c.preset)?.shaping;
			return s ? `${name} (${shapingSummary(s)})` : name;
		}
		case 'normal':
			return 'Normal';
	}
}

/** One or two words for a badge; null when normal (no badge). */
export function netBadge(
	c: NetworkCondition | undefined,
	presets: NetPreset[] = []
): string | null {
	if (!c) return null;
	switch (c.mode) {
		case 'offline':
			return 'Offline';
		case 'isolated':
			return 'Isolated';
		case 'slow':
			return c.preset ? slowName(c, presets) : 'Slow network';
		case 'normal':
			return null;
	}
}

/** What each one does, for help text. */
export const NET_HELP = {
	normal: 'Internet through the host (NAT). Inbound only through Testlab.',
	offline: 'Like an unplugged cable. The desktop and terminal still work.',
	isolated: 'Reaches only the machines in its group: no internet, host or office network.',
	slow: 'Adds latency, packet loss or a bandwidth cap.'
} as const;

/** The value of a condition picker: a mode, `preset:<id>`, or `custom`. */
export type NetChoice = 'normal' | 'offline' | 'isolated' | 'custom' | `preset:${string}`;

export function choiceOf(c: NetworkCondition | undefined): NetChoice {
	if (!c || c.mode === 'normal') return 'normal';
	if (c.mode === 'slow') return c.preset ? `preset:${c.preset}` : 'custom';
	return c.mode;
}

/** The condition a picker value means (custom values and group passed in). */
export function conditionOf(
	choice: NetChoice,
	opts: { group?: string; shaping?: NetShaping } = {}
): NetworkCondition {
	if (choice.startsWith('preset:')) return { mode: 'slow', preset: choice.slice(7) };
	if (choice === 'custom') return { mode: 'slow', shaping: opts.shaping };
	if (choice === 'isolated') {
		const g = opts.group?.trim();
		return g ? { mode: 'isolated', group: g } : { mode: 'isolated' };
	}
	return { mode: choice === 'offline' ? 'offline' : 'normal' };
}

/** Why a choice can't be used on this host, or null. */
export function unavailable(choice: NetChoice, o: NetworkOptions | undefined): string | null {
	if (!o || choice === 'normal') return null;
	const a = choice === 'offline' ? o.offline : choice === 'isolated' ? o.isolated : o.slow;
	return a.available ? null : (a.reason ?? 'Not available on this host.');
}

/** The first problem with custom slow values (labd's words), or ''. */
export function shapingProblem(s: NetShaping, o: NetworkOptions | undefined): string {
	if (!o) return '';
	const l = o.limits;
	const whole = (n: number) => Number.isInteger(n) && n >= 0;
	if (!whole(s.delay_ms) || s.delay_ms > l.max_delay_ms)
		return `Latency must be 0 to ${l.max_delay_ms} ms.`;
	if (!whole(s.jitter_ms) || s.jitter_ms > l.max_jitter_ms || s.jitter_ms > s.delay_ms)
		return `Jitter must be 0 to ${l.max_jitter_ms} ms, and no more than the latency.`;
	if (!(s.loss_pct >= 0 && s.loss_pct <= l.max_loss_pct))
		return `Packet loss must be 0 to ${l.max_loss_pct}%.`;
	if (
		s.rate_kbit !== null &&
		s.rate_kbit !== undefined &&
		!(
			Number.isInteger(s.rate_kbit) &&
			s.rate_kbit >= l.min_rate_kbit &&
			s.rate_kbit <= l.max_rate_kbit
		)
	)
		return `Bandwidth must be ${l.min_rate_kbit} to ${l.max_rate_kbit} kbit/s.`;
	if (s.delay_ms === 0 && s.loss_pct === 0 && (s.rate_kbit === null || s.rate_kbit === undefined))
		return 'Set a latency, a loss or a bandwidth cap.';
	return '';
}
