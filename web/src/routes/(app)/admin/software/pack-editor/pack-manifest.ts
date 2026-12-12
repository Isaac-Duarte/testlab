import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
import type { MagicCheck } from '#lib/api/types/MagicCheck.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
import type { PackManifest } from '#lib/api/types/PackManifest.js';

export type PackEditorSection = 'general' | 'params' | 'options' | 'os' | 'actions';

export type OsHookKey = 'install' | 'health_check' | 'uninstall' | 'pre_image_generalize';

export interface ArtifactPatch {
	default_source?: ArtifactSource;
	default_url?: string;
	magic_check?: MagicCheck;
	fallback_filename?: string;
	sha256_pin?: string;
}

export function cloneManifest(src: PackManifest): PackManifest {
	const c = JSON.parse(JSON.stringify(src)) as PackManifest;
	c.params ??= [];
	c.install_options ??= [];
	c.actions ??= [];
	c.os ??= {};
	return c;
}

export function defaultOsSpec(os: OsFamily): OsPackSpec {
	return {
		mode: 'off',
		shell: os === 'windows' ? 'powershell' : 'bash'
	};
}

export function defaultArtifactSpec() {
	return {
		default_source: 'none' as ArtifactSource,
		cache_ttl_hours: 24,
		magic_check: 'auto' as MagicCheck,
		max_bytes: 512 * 1024 * 1024,
		guest_cleanup: true
	};
}
