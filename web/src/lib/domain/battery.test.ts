import { describe, expect, it } from 'vitest';
import type { BatteryPreset } from '#lib/api/types/BatteryPreset.js';
import {
	DEFAULT_BATTERY_CONFIG,
	batterySummaryLine,
	computeBatteryHealthPercent,
	computeRemainingCapacityMwh,
	formatPowerMw,
	formatVoltageMv,
	matchBatteryPreset,
	validateBatteryDraft
} from './battery.js';

describe('battery domain helpers', () => {
	it('computes battery health and remaining capacity', () => {
		expect(computeBatteryHealthPercent(34_800, 60_000)).toBe(58);
		expect(computeBatteryHealthPercent(22_800, 60_000)).toBe(38);
		expect(computeBatteryHealthPercent(60_000, 0)).toBe(0);

		expect(
			computeRemainingCapacityMwh({
				present: true,
				charge_percent: 65,
				full_charge_capacity_mwh: 34_800
			})
		).toBe(22_620);
		expect(
			computeRemainingCapacityMwh({
				present: false,
				charge_percent: 65,
				full_charge_capacity_mwh: 34_800
			})
		).toBe(0);
	});

	it('formats summary lines, power, and voltage cleanly', () => {
		expect(batterySummaryLine(DEFAULT_BATTERY_CONFIG)).toBe('Off');
		expect(
			batterySummaryLine({
				...DEFAULT_BATTERY_CONFIG,
				enabled: true,
				ac_online: false,
				charge_percent: 65,
				state: 'discharging',
				full_charge_capacity_mwh: 34_800,
				cycle_count: 920
			})
		).toBe('65% discharging, on battery, 58% health (920 cycles)');
		expect(
			batterySummaryLine({
				...DEFAULT_BATTERY_CONFIG,
				enabled: true,
				ac_online: true,
				present: false
			})
		).toBe('No battery (AC online)');
		expect(formatPowerMw(14_000)).toBe('14,000\u00A0mW (14.0\u00A0W)');
		expect(formatPowerMw(0)).toBe('0\u00A0mW');
		expect(formatVoltageMv(11_050, true)).toBe('11,050\u00A0mV (11.05\u00A0V)');
		expect(formatVoltageMv(0, false)).toBe('0\u00A0mV');
	});

	it('matches presets and falls back to custom on drift', () => {
		const presets: BatteryPreset[] = [
			{
				id: 'degraded',
				label: 'Degraded health',
				summary: '65% discharging, 58% health, 920 cycles',
				config: {
					...DEFAULT_BATTERY_CONFIG,
					enabled: true,
					ac_online: false,
					charge_percent: 65,
					state: 'discharging',
					rate_mw: 14_000,
					full_charge_capacity_mwh: 34_800,
					cycle_count: 920,
					voltage_mv: 11_050
				}
			}
		];
		expect(matchBatteryPreset(presets[0]!.config, presets)).toBe('degraded');
		expect(matchBatteryPreset({ ...presets[0]!.config, charge_percent: 60 }, presets)).toBe(
			'custom'
		);
	});

	it('validates battery hardware bounds and invariants', () => {
		const valid = { ...DEFAULT_BATTERY_CONFIG, enabled: true };
		expect(validateBatteryDraft(valid)).toBe('');
		expect(validateBatteryDraft({ ...valid, charge_percent: 105 })).toContain('Charge');
		expect(validateBatteryDraft({ ...valid, full_charge_capacity_mwh: 95_000 })).toContain('150%');
		expect(validateBatteryDraft({ ...valid, low_percent: 20, warning_percent: 10 })).toContain(
			'Low threshold'
		);
		expect(validateBatteryDraft({ ...valid, present: true, voltage_mv: 0 })).toContain('Voltage');
		expect(validateBatteryDraft({ ...valid, present: false, voltage_mv: 0 })).toBe('');
	});
});
