// Resizing machines: permissions, grow-only disk rules, catalog minimums, and request diffs.
import type { CatalogPreset } from '#lib/api/types/CatalogPreset.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { ResizeMachineRequest } from '#lib/api/types/ResizeMachineRequest.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { SizePreset } from '#lib/api/types/SizePreset.js';
import { belowMinimum, CUSTOM_LIMITS, minimumText, PRESETS, presetResources } from './catalog.js';

export interface ResizeDraft {
	vcpus: number;
	memoryGb: number;
	diskGb: number;
}

export interface ResizeValidation {
	/** First blocking validation error, or empty string when valid. */
	problem: string;
	/** Which input caused the problem, when one field is responsible. */
	field?: 'vcpus' | 'memoryGb' | 'diskGb';
}

/** Whether a user who can manage `m` may resize it right now (non-imported, running or stopped). */
export function canResize(
	m: Pick<Machine, 'state' | 'imported'> | undefined,
	canManage: boolean
): boolean {
	return !!m && canManage && !m.imported && (m.state === 'running' || m.state === 'stopped');
}

/**
 * Why Resize isn't offered right now (undefined = it is). The caller checks `canManage`;
 * labd checks everything again.
 */
export function resizeBlocker(
	m: Pick<Machine, 'state' | 'imported'>,
	busy = false
): string | undefined {
	if (m.imported) return 'Imported machines can’t be resized.';
	if (m.state === 'archived') return 'Restore the machine before resizing it.';
	if (m.state === 'hibernated')
		return 'Resume and stop it, or discard saved state before resizing.';
	if (busy) return 'Wait for the current job to finish.';
	if (m.state !== 'running' && m.state !== 'stopped')
		return 'Stop or start the machine before resizing it.';
	return undefined;
}

/** Seed the dialog's numeric inputs from a machine's current resources. */
export function draftFromResources(r: Resources): ResizeDraft {
	return {
		vcpus: r.vcpus,
		memoryGb: Math.round((r.memory_mib / 1024) * 100) / 100,
		diskGb: r.disk_gib
	};
}

/** Convert dialog numeric inputs back into API `Resources`. */
export function resourcesFromDraft(d: ResizeDraft): Resources {
	return {
		vcpus: d.vcpus,
		memory_mib: Math.round(d.memoryGb * 1024),
		disk_gib: d.diskGb
	};
}

/**
 * Target resources for a size preset on an existing machine: disk can only grow, so keep
 * the machine's current disk size if it is already larger than the preset.
 */
export function presetForResize(preset: Resources, current: Resources): Resources {
	return {
		vcpus: preset.vcpus,
		memory_mib: preset.memory_mib,
		disk_gib: Math.max(preset.disk_gib, current.disk_gib)
	};
}

/** Which preset matches `next` (after clamping disk to `current.disk_gib`), or `'custom'`. */
export function matchingPreset(
	next: Resources,
	current: Resources,
	os: OsFamily,
	presets?: CatalogPreset[]
): SizePreset {
	for (const p of PRESETS) {
		const base = presetResources(p.id, os, presets);
		if (!base) continue;
		const clamped = presetForResize(base, current);
		if (
			next.vcpus === clamped.vcpus &&
			next.memory_mib === clamped.memory_mib &&
			next.disk_gib === clamped.disk_gib
		) {
			return p.id;
		}
	}
	return 'custom';
}

/** True when at least one resource differs from `current`. */
export function hasResizeChanges(current: Resources, next: Resources): boolean {
	return (
		next.vcpus !== current.vcpus ||
		next.memory_mib !== current.memory_mib ||
		next.disk_gib !== current.disk_gib
	);
}

/** Validate a resize draft against server bounds, grow-only disk, and OS catalog minimums. */
export function validateResize(
	draft: ResizeDraft,
	current: Resources,
	osName: string,
	min?: Resources
): ResizeValidation {
	const [c0, c1] = CUSTOM_LIMITS.vcpus;
	const [r0, r1] = CUSTOM_LIMITS.memoryGb;
	const [, d1] = CUSTOM_LIMITS.diskGb;

	if (!Number.isInteger(draft.vcpus) || draft.vcpus < c0 || draft.vcpus > c1) {
		return { problem: `vCPU must be a whole number between ${c0} and ${c1}.`, field: 'vcpus' };
	}
	if (!Number.isFinite(draft.memoryGb) || draft.memoryGb < r0 || draft.memoryGb > r1) {
		return { problem: `RAM must be between ${r0} and ${r1} GB.`, field: 'memoryGb' };
	}
	if (!Number.isInteger(draft.diskGb)) {
		return {
			problem: `Disk must be a whole number between ${current.disk_gib} and ${d1} GB.`,
			field: 'diskGb'
		};
	}
	if (draft.diskGb < current.disk_gib) {
		return {
			problem: `Disk can only grow (currently ${current.disk_gib} GB).`,
			field: 'diskGb'
		};
	}
	if (draft.diskGb > d1) {
		return {
			problem: `Disk must be at most ${d1} GB.`,
			field: 'diskGb'
		};
	}

	const next = resourcesFromDraft(draft);
	if (belowMinimum(next, min)) {
		const field =
			min && next.vcpus < min.vcpus
				? 'vcpus'
				: min && next.memory_mib < min.memory_mib
					? 'memoryGb'
					: 'diskGb';
		return {
			problem: minimumText(osName, min) ?? 'Below the minimum size for this system.',
			field
		};
	}

	return { problem: '' };
}

/**
 * Build the minimal `ResizeMachineRequest` containing only fields that differ from `current`,
 * or `null` when nothing changed.
 */
export function buildResizeRequest(
	current: Resources,
	next: Resources,
	restart: boolean
): ResizeMachineRequest | null {
	if (!hasResizeChanges(current, next)) return null;
	const req: ResizeMachineRequest = { restart };
	if (next.vcpus !== current.vcpus) req.vcpus = next.vcpus;
	if (next.memory_mib !== current.memory_mib) req.memory_mib = next.memory_mib;
	if (next.disk_gib !== current.disk_gib) req.disk_gib = next.disk_gib;
	return req;
}
