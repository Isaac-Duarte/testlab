import { describe, expect, it } from 'vitest';
import type { PackManifest } from '#lib/api/types/PackManifest.js';
import { emptyPackManifest } from '#lib/domain/packs.js';
import { cloneManifest, defaultArtifactSpec, defaultOsSpec } from './pack-manifest.js';

describe('pack-manifest helpers', () => {
	it('cloneManifest deep-clones nested fields without mutating the source manifest', () => {
		const src: PackManifest = {
			...emptyPackManifest(),
			slug: 'endpoint-sensor',
			name: 'Endpoint Sensor',
			params: [
				{
					key: 'api_token',
					label: 'API token',
					kind: 'secret',
					required: true,
					scrub: true,
					member_visible: false
				},
				{
					key: 'env',
					label: 'Environment',
					kind: 'enum',
					required: false,
					scrub: false,
					member_visible: true,
					default: 'staging',
					values: ['staging', 'prod']
				}
			],
			install_options: [
				{
					key: 'reboot',
					label: 'Reboot after install',
					kind: 'bool',
					default: false,
					defer_start: false
				}
			],
			os: {
				windows: {
					mode: 'automatic',
					shell: 'powershell',
					artifact: {
						...defaultArtifactSpec(),
						default_source: 'download',
						default_url: 'https://downloads.example.com/sensor.msi'
					},
					install: { script: 'msiexec /i "$env:LAB_ARTIFACT" /qn', needs_artifact: true }
				}
			},
			actions: [
				{
					slug: 'reconnect',
					label: 'Reconnect',
					description: 'Restart the sensor service',
					confirm: false,
					requires_installed: true,
					recheck_health: true,
					params: [],
					os: { windows: { script: 'Restart-Service sensor', needs_artifact: false } }
				}
			]
		};

		const copy = cloneManifest(src);
		expect(copy).toEqual(src);
		expect(copy).not.toBe(src);
		expect(copy.params).not.toBe(src.params);
		expect(copy.os.windows).not.toBe(src.os.windows);

		// Mutating nested collections in the clone leaves the source untouched.
		copy.name = 'Modified Sensor';
		copy.params![0]!.label = 'Changed';
		copy.params![1]!.values!.push('dev');
		copy.install_options![0]!.label = 'Updated option';
		copy.os.windows!.artifact!.default_url = 'https://other.example.com/new.msi';
		copy.actions![0]!.label = 'Force reconnect';

		expect(src.name).toBe('Endpoint Sensor');
		expect(src.params![0]!.label).toBe('API token');
		expect(src.params![1]!.values).toEqual(['staging', 'prod']);
		expect(src.install_options![0]!.label).toBe('Reboot after install');
		expect(src.os.windows!.artifact!.default_url).toBe('https://downloads.example.com/sensor.msi');
		expect(src.actions![0]!.label).toBe('Reconnect');
	});

	it('cloneManifest initializes omitted optional collections and os map', () => {
		const minimal = {
			schema_version: 1,
			slug: 'minimal-pack',
			name: 'Minimal Pack',
			version: '0.1.0',
			category: 'general',
			description: '',
			health: { on_revert: true, on_boot: false }
		} as PackManifest;

		const cloned = cloneManifest(minimal);
		expect(cloned.params).toEqual([]);
		expect(cloned.install_options).toEqual([]);
		expect(cloned.actions).toEqual([]);
		expect(cloned.os).toEqual({});
	});

	it('defaultOsSpec selects powershell on Windows and bash on Linux and macOS', () => {
		expect(defaultOsSpec('windows')).toEqual({ mode: 'off', shell: 'powershell' });
		expect(defaultOsSpec('linux')).toEqual({ mode: 'off', shell: 'bash' });
		expect(defaultOsSpec('mac_os')).toEqual({ mode: 'off', shell: 'bash' });
	});

	it('defaultArtifactSpec returns fresh safe defaults on each call', () => {
		const a = defaultArtifactSpec();
		const b = defaultArtifactSpec();
		expect(a).toEqual({
			default_source: 'none',
			cache_ttl_hours: 24,
			magic_check: 'auto',
			max_bytes: 512 * 1024 * 1024,
			guest_cleanup: true
		});
		expect(a).not.toBe(b);
		a.cache_ttl_hours = 1;
		expect(b.cache_ttl_hours).toBe(24);
	});
});
