// Virtual ACPI battery & AC adapter domain helpers, formatting, and validation.
import type { BatteryConfig } from '#lib/api/types/BatteryConfig.js';
import type { BatteryLimits } from '#lib/api/types/BatteryLimits.js';
import type { BatteryPreset } from '#lib/api/types/BatteryPreset.js';
import type { BatteryState } from '#lib/api/types/BatteryState.js';

export type WizardBatteryPreset =
	| 'off'
	| 'healthy_ac'
	| 'discharging'
	| 'charging'
	| 'low'
	| 'critical'
	| 'degraded'
	| 'worn_out'
	| 'missing';

export const WIZARD_BATTERY_OPTIONS: readonly { value: WizardBatteryPreset; label: string }[] = [
	{ value: 'off', label: 'Off' },
	{ value: 'healthy_ac', label: 'Healthy on AC (100%, 100% health)' },
	{ value: 'discharging', label: 'Discharging (72%, 15 W draw)' },
	{ value: 'charging', label: 'Charging (45%, 35 W input)' },
	{ value: 'low', label: 'Low battery (9%, 12 W draw)' },
	{ value: 'critical', label: 'Critical battery (3%, 10 W draw)' },
	{ value: 'degraded', label: 'Degraded health (65%, 58% health)' },
	{ value: 'worn_out', label: 'Worn-out battery (40%, 38% health)' },
	{ value: 'missing', label: 'No battery (AC only)' }
];

export const BATTERY_PRESET_SHORT_LABELS: Record<Exclude<WizardBatteryPreset, 'off'>, string> = {
	healthy_ac: 'Healthy on AC',
	discharging: 'Discharging',
	charging: 'Charging',
	low: 'Low battery',
	critical: 'Critical battery',
	degraded: 'Degraded health',
	worn_out: 'Worn-out battery',
	missing: 'No battery (AC only)'
};

export const BATTERY_STATE_LABELS: Record<BatteryState, string> = {
	full: 'Full',
	charging: 'Charging',
	discharging: 'Discharging',
	not_charging: 'Not charging',
	critical: 'Critical'
};

export const BATTERY_STATES: readonly { value: BatteryState; label: string }[] = [
	{ value: 'full', label: 'Full' },
	{ value: 'charging', label: 'Charging' },
	{ value: 'discharging', label: 'Discharging' },
	{ value: 'not_charging', label: 'Not charging' },
	{ value: 'critical', label: 'Critical' }
];

export const DEFAULT_BATTERY_LIMITS: BatteryLimits = {
	min_charge_percent: 0,
	max_charge_percent: 100,
	min_health_percent: 1,
	max_health_percent: 150,
	max_rate_mw: 500_000,
	min_capacity_mwh: 100,
	max_capacity_mwh: 1_000_000,
	max_cycle_count: 100_000,
	min_voltage_mv: 1_000,
	max_voltage_mv: 60_000,
	max_string_len: 32
};

export const DEFAULT_BATTERY_CONFIG: BatteryConfig = {
	enabled: false,
	ac_online: true,
	present: true,
	charge_percent: 100,
	state: 'full',
	rate_mw: 0,
	design_capacity_mwh: 60_000,
	full_charge_capacity_mwh: 60_000,
	cycle_count: 12,
	design_voltage_mv: 11_400,
	voltage_mv: 12_540,
	warning_percent: 10,
	low_percent: 5,
	model: 'TL-BAT01',
	serial: 'TL000001',
	chemistry: 'LION',
	oem: 'Testlab'
};

/** Compute battery health percentage rounded to 0.1% (`full / design * 100`). */
export function computeBatteryHealthPercent(fullMwh: number, designMwh: number): number {
	if (!Number.isFinite(fullMwh) || !Number.isFinite(designMwh) || designMwh <= 0) return 0;
	const pct = Math.round((fullMwh / designMwh) * 1000) / 10;
	return pct === 0 ? 0 : pct;
}

/** Compute remaining battery capacity in mWh (`0` when battery is removed). */
export function computeRemainingCapacityMwh(
	cfg: Pick<BatteryConfig, 'present' | 'charge_percent' | 'full_charge_capacity_mwh'>
): number {
	if (!cfg.present || !Number.isFinite(cfg.charge_percent)) return 0;
	const pct = Math.min(100, Math.max(0, cfg.charge_percent));
	return Math.round((cfg.full_charge_capacity_mwh * pct) / 100);
}

/** Format an integer with thin-safe locale separators (e.g. `34,800`). */
export function formatInt(n: number): string {
	return Number.isFinite(n) ? Math.round(n).toLocaleString('en-US') : '—';
}

/** Format milliwatts as both mW and W with non-breaking unit spaces (e.g. `14,000 mW (14.0 W)`). */
export function formatPowerMw(mw: number): string {
	if (!Number.isFinite(mw) || mw <= 0) return '0\u00A0mW';
	const w = (mw / 1000).toFixed(1);
	return `${formatInt(mw)}\u00A0mW (${w}\u00A0W)`;
}

/** Format millivolts as mV and V with non-breaking unit spaces (e.g. `11,050 mV (11.05 V)`). */
export function formatVoltageMv(mv: number, present: boolean): string {
	if (!present && mv === 0) return '0\u00A0mV';
	if (!Number.isFinite(mv)) return '—';
	const v = (mv / 1000).toFixed(2);
	return `${formatInt(mv)}\u00A0mV (${v}\u00A0V)`;
}

/** Format a percentage without trailing `.0` (`58%` or `58.5%`). */
export function formatPct(pct: number): string {
	if (!Number.isFinite(pct)) return '—';
	const rounded = Math.round(pct * 10) / 10;
	return Number.isInteger(rounded) ? `${rounded}%` : `${rounded.toFixed(1)}%`;
}

/** One-line summary of an enabled battery configuration for agent briefs and previews. */
export function batterySummaryLine(cfg: BatteryConfig): string {
	if (!cfg.enabled) return 'Off';
	if (!cfg.present) {
		return cfg.ac_online ? 'No battery (AC online)' : 'No battery (AC offline)';
	}
	const health = computeBatteryHealthPercent(cfg.full_charge_capacity_mwh, cfg.design_capacity_mwh);
	const ac = cfg.ac_online ? ', AC online' : ', on battery';
	return `${formatPct(cfg.charge_percent)} ${BATTERY_STATE_LABELS[cfg.state].toLowerCase()}${ac}, ${formatPct(health)} health (${formatInt(cfg.cycle_count)} cycles)`;
}

/** Return the matching preset ID when `cfg` matches a built-in preset, or `'custom'`. */
export function matchBatteryPreset(cfg: BatteryConfig, presets: readonly BatteryPreset[]): string {
	if (!cfg.enabled) return 'custom';
	for (const p of presets) {
		const c = p.config;
		if (
			c.ac_online === cfg.ac_online &&
			c.present === cfg.present &&
			c.state === cfg.state &&
			Math.abs(c.charge_percent - cfg.charge_percent) < 0.05 &&
			c.rate_mw === cfg.rate_mw &&
			c.design_capacity_mwh === cfg.design_capacity_mwh &&
			c.full_charge_capacity_mwh === cfg.full_charge_capacity_mwh &&
			c.cycle_count === cfg.cycle_count &&
			c.voltage_mv === cfg.voltage_mv &&
			c.warning_percent === cfg.warning_percent &&
			c.low_percent === cfg.low_percent
		) {
			return p.id;
		}
	}
	return 'custom';
}

/** Validate an edited battery draft against hardware bounds; returns `''` when valid. */
export function validateBatteryDraft(
	d: BatteryConfig,
	limits: BatteryLimits = DEFAULT_BATTERY_LIMITS
): string {
	if (
		!Number.isFinite(d.charge_percent) ||
		d.charge_percent < limits.min_charge_percent ||
		d.charge_percent > limits.max_charge_percent
	) {
		return `Charge must be between ${limits.min_charge_percent}% and ${limits.max_charge_percent}%.`;
	}
	if (!Number.isInteger(d.rate_mw) || d.rate_mw < 0 || d.rate_mw > limits.max_rate_mw) {
		return `Power rate must be a whole number between 0 and ${formatInt(limits.max_rate_mw)} mW.`;
	}
	if (
		!Number.isInteger(d.design_capacity_mwh) ||
		d.design_capacity_mwh < limits.min_capacity_mwh ||
		d.design_capacity_mwh > limits.max_capacity_mwh
	) {
		return `Design capacity must be between ${formatInt(limits.min_capacity_mwh)} and ${formatInt(limits.max_capacity_mwh)} mWh.`;
	}
	if (
		!Number.isInteger(d.full_charge_capacity_mwh) ||
		d.full_charge_capacity_mwh < limits.min_capacity_mwh ||
		d.full_charge_capacity_mwh > limits.max_capacity_mwh
	) {
		return `Full-charge capacity must be between ${formatInt(limits.min_capacity_mwh)} and ${formatInt(limits.max_capacity_mwh)} mWh.`;
	}
	const maxFull = Math.floor((d.design_capacity_mwh * limits.max_health_percent) / 100);
	if (d.full_charge_capacity_mwh > maxFull) {
		return `Full-charge capacity (${formatInt(d.full_charge_capacity_mwh)} mWh) cannot exceed ${limits.max_health_percent}% of design capacity (${formatInt(maxFull)} mWh).`;
	}
	if (
		!Number.isInteger(d.cycle_count) ||
		d.cycle_count < 0 ||
		d.cycle_count > limits.max_cycle_count
	) {
		return `Cycle count must be between 0 and ${formatInt(limits.max_cycle_count)}.`;
	}
	const validVoltage =
		Number.isInteger(d.voltage_mv) &&
		((d.voltage_mv >= limits.min_voltage_mv && d.voltage_mv <= limits.max_voltage_mv) ||
			(!d.present && d.voltage_mv === 0));
	if (!validVoltage) {
		return d.present
			? `Voltage must be between ${formatInt(limits.min_voltage_mv)} and ${formatInt(limits.max_voltage_mv)} mV.`
			: `Voltage must be 0 or between ${formatInt(limits.min_voltage_mv)} and ${formatInt(limits.max_voltage_mv)} mV when the battery is removed.`;
	}
	if (!Number.isInteger(d.warning_percent) || d.warning_percent < 0 || d.warning_percent > 100) {
		return 'Warning threshold must be between 0% and 100%.';
	}
	if (!Number.isInteger(d.low_percent) || d.low_percent < 0 || d.low_percent > 100) {
		return 'Low threshold must be between 0% and 100%.';
	}
	if (d.low_percent > d.warning_percent) {
		return `Low threshold (${d.low_percent}%) cannot exceed warning threshold (${d.warning_percent}%).`;
	}
	return '';
}
