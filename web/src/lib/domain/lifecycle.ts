// Expiry ("Deletes itself") and idle hibernation / auto-stop, as people read them. labd does the
// work; these only word it. `idle_stop_at` comes from labd (it knows about open consoles
// and running jobs); `expires_at` is the stored date.
import type { IdleAction } from '#lib/api/types/IdleAction.js';
import type { LifecycleSettings } from '#lib/api/types/LifecycleSettings.js';
import type { Machine } from '#lib/api/types/Machine.js';
import { dateOnly, plural } from './format.js';

/** The card warns this long before an idle hibernate or stop. */
export const IDLE_WARN_MS = 60 * 60_000;

/** Choices for "Deletes itself" on the machine page (days from now). */
export const EXPIRY_CHOICES = [1, 3, 7, 14, 30, 90] as const;

/**
 * "Stopped after 4 h idle." / "Hibernated after 4 h idle." when labd acted for idleness,
 * else "Hibernated." or "Stopped.".
 */
export function stoppedText(m: Pick<Machine, 'state' | 'idle_stopped_hours'>): string {
	if (m.state === 'hibernated') {
		return m.idle_stopped_hours !== null && m.idle_stopped_hours !== undefined
			? `Hibernated after ${m.idle_stopped_hours} h idle.`
			: 'Hibernated.';
	}
	return m.state === 'stopped' &&
		m.idle_stopped_hours !== null &&
		m.idle_stopped_hours !== undefined
		? `Stopped after ${m.idle_stopped_hours} h idle.`
		: 'Stopped.';
}

/** Days from now a machine may be set to delete itself (labd refuses anything else). */
export const EXPIRY_LIMITS = [1, 365] as const;

/** Why `days` can't be a deletion date, or '' when it can. */
export function expiryDaysProblem(days: number): string {
	const [lo, hi] = EXPIRY_LIMITS;
	return Number.isInteger(days) && days >= lo && days <= hi
		? ''
		: `Pick a whole number of days from ${lo} to ${hi}.`;
}

const pad = (n: number) => String(n).padStart(2, '0');

/** Whole local calendar days from `now` to `at` (0 = today, 1 = tomorrow). */
function calendarDays(at: Date, now: Date): number {
	const a = new Date(at.getFullYear(), at.getMonth(), at.getDate());
	const b = new Date(now.getFullYear(), now.getMonth(), now.getDate());
	return Math.round((a.getTime() - b.getTime()) / 86_400_000);
}

/** "today at 14:00", "tomorrow", "in 3 days", or null once the date has passed. */
export function expiryWhen(expiresAt: string, now = new Date()): string | null {
	const at = new Date(expiresAt);
	if (Number.isNaN(at.getTime())) return null;
	if (at.getTime() <= now.getTime()) return null;
	const days = calendarDays(at, now);
	if (days <= 0) return `today at ${pad(at.getHours())}:${pad(at.getMinutes())}`;
	if (days === 1) return 'tomorrow';
	return `in ${plural(days, 'day')}`;
}

/** The card chip: "Deletes itself tomorrow", "Deletes itself soon"; null when it won't. */
export function expiryChip(
	m: Machine,
	settings: LifecycleSettings | undefined,
	now = new Date()
): string | null {
	if (!m.expires_at || m.imported || m.state === 'archived') return null;
	if (settings && !settings.expiry_enabled) return null;
	const when = expiryWhen(m.expires_at, now);
	return when ? `Deletes itself ${when}` : 'Deletes itself soon';
}

/** Deletion is a day away or less: say it louder. */
export function expirySoon(m: Machine, now = new Date()): boolean {
	return !!m.expires_at && Date.parse(m.expires_at) - now.getTime() <= 86_400_000;
}

/** The "Deletes itself" detail row on the machine page. */
export function expiryDetail(
	m: Machine,
	settings: LifecycleSettings | undefined,
	now = new Date()
): string {
	if (m.imported) return 'Never (imported)';
	if (!m.expires_at) return 'Never';
	const date = dateOnly(m.expires_at);
	if (settings && !settings.expiry_enabled) return `${date} (automatic deletion is off)`;
	if (m.state === 'archived') return `${date} (not while archived)`;
	const when = expiryWhen(m.expires_at, now);
	return when ? `${date}, ${when}` : `${date}, soon`;
}

/** "25 min", "1 h 5 min". */
function minutes(ms: number): string {
	const m = Math.max(1, Math.ceil(ms / 60_000));
	if (m < 60) return `${m} min`;
	const h = Math.floor(m / 60);
	const rest = m % 60;
	return `${h} h${rest ? ` ${rest} min` : ''}`;
}

/** "Stops in 25 min if idle" or "Hibernates in 25 min if idle" within the warning window, else null. */
export function idleWarning(
	m: Machine,
	now = new Date(),
	action: IdleAction = 'hibernate'
): string | null {
	if (!m.idle_stop_at) return null;
	const left = Date.parse(m.idle_stop_at) - now.getTime();
	if (Number.isNaN(left) || left > IDLE_WARN_MS) return null;
	const verb = action === 'hibernate' ? 'Hibernates' : 'Stops';
	return left <= 0 ? `${verb} soon if idle` : `${verb} in ${minutes(left)} if idle`;
}

/** The "Stops/Hibernates when idle" detail row on the machine page. */
export function idleDetail(
	m: Machine,
	settings: LifecycleSettings | undefined,
	now = new Date()
): string {
	if (m.imported) return 'Never (imported)';
	if (!settings) return '…';
	if (settings.idle_stop_hours === 0) return 'Never (off for everyone)';
	if (m.keep_running) return 'Never (Keep running is on)';
	if (idleWarning(m, now, settings.idle_action) && m.idle_stop_at) {
		const left = Date.parse(m.idle_stop_at) - now.getTime();
		return left <= 0 ? 'Soon, if still idle' : `In ${minutes(left)}, if still idle`;
	}
	return `After ${settings.idle_stop_hours} h without use`;
}
