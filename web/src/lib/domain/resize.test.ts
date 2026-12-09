import { describe, expect, it } from 'vitest';
import type { Resources } from '#lib/api/types/Resources.js';
import { GIB, archived, machine } from '#lib/test-fixtures.js';
import {
	buildResizeRequest,
	canResize,
	draftFromResources,
	hasResizeChanges,
	matchingPreset,
	presetForResize,
	resizeBlocker,
	resourcesFromDraft,
	validateResize
} from './resize.js';

const cur: Resources = { vcpus: 4, memory_mib: 8 * GIB, disk_gib: 80 };
const winMin: Resources = { vcpus: 2, memory_mib: 4 * GIB, disk_gib: 64 };

describe('canResize and resizeBlocker', () => {
	it('allows running and stopped non-imported machines when the user can manage them', () => {
		expect(canResize(machine({ state: 'stopped' }), true)).toBe(true);
		expect(canResize(machine({ state: 'running' }), true)).toBe(true);
		expect(resizeBlocker(machine({ state: 'stopped' }))).toBeUndefined();
		expect(resizeBlocker(machine({ state: 'running' }))).toBeUndefined();
	});

	it('refuses when user cannot manage, machine is imported, archived, busy, or transient', () => {
		expect(canResize(undefined, true)).toBe(false);
		expect(canResize(machine({ state: 'stopped' }), false)).toBe(false);
		expect(canResize(machine({ imported: true, state: 'stopped' }), true)).toBe(false);
		expect(canResize(archived(), true)).toBe(false);
		expect(canResize(machine({ state: 'creating' }), true)).toBe(false);
		expect(canResize(machine({ state: 'error' }), true)).toBe(false);

		expect(resizeBlocker(machine({ imported: true }))).toMatch(/Imported/);
		expect(resizeBlocker(archived())).toMatch(/Restore/);
		expect(resizeBlocker(machine({ state: 'running' }), true)).toMatch(/current job/);
		expect(resizeBlocker(machine({ state: 'error' }))).toMatch(/Stop or start/);
	});
});

describe('presetForResize and matchingPreset', () => {
	it('clamps preset disk up to the machine’s current disk size', () => {
		const smallWin: Resources = { vcpus: 2, memory_mib: 4 * GIB, disk_gib: 64 };
		expect(presetForResize(smallWin, cur)).toEqual({
			vcpus: 2,
			memory_mib: 4 * GIB,
			disk_gib: 80
		});
		const largeWin: Resources = { vcpus: 8, memory_mib: 16 * GIB, disk_gib: 128 };
		expect(presetForResize(largeWin, cur)).toEqual(largeWin);
	});

	it('identifies matching presets (with clamped disk) and falls back to custom', () => {
		expect(matchingPreset({ vcpus: 2, memory_mib: 4 * GIB, disk_gib: 80 }, cur, 'windows')).toBe(
			'small'
		);
		expect(matchingPreset(cur, cur, 'windows')).toBe('medium');
		expect(matchingPreset({ vcpus: 8, memory_mib: 16 * GIB, disk_gib: 128 }, cur, 'windows')).toBe(
			'large'
		);
		expect(matchingPreset({ vcpus: 6, memory_mib: 12 * GIB, disk_gib: 80 }, cur, 'windows')).toBe(
			'custom'
		);
	});
});

describe('draft conversion and change detection', () => {
	it('round-trips fractional GB RAM cleanly', () => {
		const halfGb: Resources = { vcpus: 1, memory_mib: 512, disk_gib: 24 };
		const draft = draftFromResources(halfGb);
		expect(draft).toEqual({ vcpus: 1, memoryGb: 0.5, diskGb: 24 });
		expect(resourcesFromDraft(draft)).toEqual(halfGb);
	});

	it('detects whether any resource actually changed', () => {
		expect(hasResizeChanges(cur, { ...cur })).toBe(false);
		expect(hasResizeChanges(cur, { ...cur, vcpus: 8 })).toBe(true);
		expect(hasResizeChanges(cur, { ...cur, memory_mib: 16 * GIB })).toBe(true);
		expect(hasResizeChanges(cur, { ...cur, disk_gib: 100 })).toBe(true);
	});
});

describe('validateResize', () => {
	it('accepts valid changes at or above minimums and current disk', () => {
		expect(
			validateResize({ vcpus: 8, memoryGb: 16, diskGb: 128 }, cur, 'Windows 11', winMin)
		).toEqual({ problem: '' });
		expect(
			validateResize({ vcpus: 2, memoryGb: 4, diskGb: 80 }, cur, 'Windows 11', winMin)
		).toEqual({
			problem: ''
		});
	});

	it('rejects shrinking the disk', () => {
		const res = validateResize({ vcpus: 4, memoryGb: 8, diskGb: 64 }, cur, 'Windows 11', winMin);
		expect(res.field).toBe('diskGb');
		expect(res.problem).toContain('only grow');
		expect(res.problem).toContain('80 GB');
	});

	it('enforces OS catalog minimums for vCPU and RAM', () => {
		const lowCpu = validateResize({ vcpus: 1, memoryGb: 8, diskGb: 80 }, cur, 'Windows 11', winMin);
		expect(lowCpu.field).toBe('vcpus');
		expect(lowCpu.problem).toContain('Windows 11 needs at least 2 vCPU');

		const lowRam = validateResize({ vcpus: 4, memoryGb: 2, diskGb: 80 }, cur, 'Windows 11', winMin);
		expect(lowRam.field).toBe('memoryGb');
		expect(lowRam.problem).toContain('4 GB RAM');
	});

	it('enforces server limits and whole numbers', () => {
		expect(validateResize({ vcpus: 0, memoryGb: 8, diskGb: 80 }, cur, 'Linux').field).toBe('vcpus');
		expect(validateResize({ vcpus: 65, memoryGb: 8, diskGb: 80 }, cur, 'Linux').field).toBe(
			'vcpus'
		);
		expect(validateResize({ vcpus: 2.5, memoryGb: 8, diskGb: 80 }, cur, 'Linux').field).toBe(
			'vcpus'
		);
		expect(validateResize({ vcpus: 4, memoryGb: 0.25, diskGb: 80 }, cur, 'Linux').field).toBe(
			'memoryGb'
		);
		expect(validateResize({ vcpus: 4, memoryGb: 300, diskGb: 80 }, cur, 'Linux').field).toBe(
			'memoryGb'
		);
		expect(validateResize({ vcpus: 4, memoryGb: 8, diskGb: 80.5 }, cur, 'Linux').field).toBe(
			'diskGb'
		);
		expect(validateResize({ vcpus: 4, memoryGb: 8, diskGb: 5000 }, cur, 'Linux').field).toBe(
			'diskGb'
		);
	});
});

describe('buildResizeRequest', () => {
	it('returns null when nothing changed', () => {
		expect(buildResizeRequest(cur, { ...cur }, false)).toBeNull();
		expect(buildResizeRequest(cur, { ...cur }, true)).toBeNull();
	});

	it('includes only changed resource fields plus restart', () => {
		expect(buildResizeRequest(cur, { ...cur, memory_mib: 16 * GIB }, false)).toEqual({
			memory_mib: 16 * GIB,
			restart: false
		});
		expect(
			buildResizeRequest(cur, { vcpus: 8, memory_mib: 16 * GIB, disk_gib: 128 }, true)
		).toEqual({
			vcpus: 8,
			memory_mib: 16 * GIB,
			disk_gib: 128,
			restart: true
		});
	});
});
