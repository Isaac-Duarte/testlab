import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
import type { ParamDef } from '#lib/api/types/ParamDef.js';

export interface PackActionTarget {
	pack: MachinePackDetail;
	action: PackActionDef;
}

/** Filter parameter definitions to non-secret params applicable to `os`. */
export function visibleParams(params: ParamDef[] | undefined, os: OsFamily): ParamDef[] {
	return (params ?? []).filter(
		(p) => p.kind !== 'secret' && (!p.os_only || p.os_only.length === 0 || p.os_only.includes(os))
	);
}

/** Stringify scalar form parameter values for `<input>` / `<select>` bindings. */
export function asText(v: unknown): string {
	return typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean' ? String(v) : '';
}
