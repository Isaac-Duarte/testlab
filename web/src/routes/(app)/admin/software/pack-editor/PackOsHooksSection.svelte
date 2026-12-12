<script lang="ts">
	// Per-OS mode, shell, installer artifact, lifecycle scripts, logs, and guided steps editor.
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { PackMode } from '#lib/api/types/PackMode.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import PackArtifactCard from './PackArtifactCard.svelte';
	import {
		defaultArtifactSpec,
		defaultOsSpec,
		type ArtifactPatch,
		type OsHookKey
	} from './pack-manifest.js';

	let {
		manifest = $bindable(),
		osTab = $bindable<OsFamily>('windows'),
		pack,
		readOnly
	}: {
		manifest: PackManifest;
		osTab?: OsFamily;
		pack: SoftwarePack | null;
		readOnly: boolean;
	} = $props();

	function ensureOsSpec(os: OsFamily): OsPackSpec {
		const existing = manifest.os[os];
		if (existing) return existing;
		const created = defaultOsSpec(os);
		manifest.os[os] = created;
		return created;
	}

	const curOsSpec = $derived.by((): OsPackSpec => manifest.os[osTab] ?? defaultOsSpec(osTab));

	function commitOsSpec(spec: OsPackSpec) {
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsMode(mode: PackMode) {
		const spec = ensureOsSpec(osTab);
		spec.mode = mode;
		commitOsSpec(spec);
	}

	function setOsShell(shell: PackShell) {
		const spec = ensureOsSpec(osTab);
		spec.shell = shell;
		commitOsSpec(spec);
	}

	function setOsHookScript(hook: OsHookKey, script: string) {
		const spec = ensureOsSpec(osTab);
		if (!script.trim()) {
			delete spec[hook];
		} else {
			spec[hook] = {
				needs_artifact: spec[hook]?.needs_artifact ?? hook === 'install',
				timeout_secs: spec[hook]?.timeout_secs,
				post_check_wait_secs: spec[hook]?.post_check_wait_secs,
				script
			};
		}
		commitOsSpec(spec);
	}

	function setOsNeedsArtifact(hook: OsHookKey, needs: boolean) {
		const spec = ensureOsSpec(osTab);
		const existing = spec[hook] ?? { needs_artifact: needs, script: '' };
		spec[hook] = { ...existing, needs_artifact: needs };
		commitOsSpec(spec);
	}

	function setOsArtifact(patch: ArtifactPatch) {
		const spec = ensureOsSpec(osTab);
		const prev = spec.artifact ?? defaultArtifactSpec();
		const next = { ...prev, ...patch };
		if (!next.default_url) delete next.default_url;
		if (!next.fallback_filename) delete next.fallback_filename;
		if (!next.sha256_pin) delete next.sha256_pin;
		spec.artifact = next;
		commitOsSpec(spec);
	}

	function setGuidedStepsText(raw: string) {
		const spec = ensureOsSpec(osTab);
		const lines = raw
			.split(/\n---\n/)
			.map((s) => s.trim())
			.filter(Boolean);
		if (lines.length === 0) delete spec.guided;
		else spec.guided = { steps: lines };
		commitOsSpec(spec);
	}

	function setLogsPathsText(raw: string) {
		const spec = ensureOsSpec(osTab);
		const roots = raw
			.split('\n')
			.map((s) => s.trim())
			.filter(Boolean);
		if (roots.length === 0 && !spec.logs?.script) {
			delete spec.logs;
		} else {
			spec.logs = {
				...(spec.logs ?? {}),
				paths: roots.map((root) => ({ root, include_rotated: true }))
			};
		}
		commitOsSpec(spec);
	}
</script>

<div class="seg" role="group" aria-label="Operating system">
	{#each PACK_OSES as item (item.os)}
		<button type="button" aria-pressed={osTab === item.os} onclick={() => (osTab = item.os)}>
			{item.label}
		</button>
	{/each}
</div>

<div class="two-col">
	<div class="field">
		<label class="label" for="os-mode">Mode</label>
		<select
			id="os-mode"
			class="input sm"
			disabled={readOnly}
			value={curOsSpec.mode}
			onchange={(e) => setOsMode(e.currentTarget.value as PackMode)}
		>
			<option value="off">Off</option>
			<option value="automatic">Automatic</option>
			<option value="guided">Guided checklist</option>
		</select>
	</div>
	<div class="field">
		<label class="label" for="os-shell">Shell</label>
		<select
			id="os-shell"
			class="input sm"
			disabled={readOnly}
			value={curOsSpec.shell ?? (osTab === 'windows' ? 'powershell' : 'bash')}
			onchange={(e) => setOsShell(e.currentTarget.value as PackShell)}
		>
			<option value="powershell">powershell</option>
			<option value="pwsh">pwsh</option>
			<option value="bash">bash</option>
			<option value="sh">sh</option>
		</select>
	</div>
</div>

{#if curOsSpec.mode === 'automatic'}
	<PackArtifactCard {pack} {osTab} spec={curOsSpec} {readOnly} onpatch={setOsArtifact} />

	<div class="field">
		<div class="between">
			<label class="label" for="hk-install">Install script</label>
			<label class="check">
				<input
					type="checkbox"
					disabled={readOnly}
					checked={curOsSpec.install?.needs_artifact ?? false}
					onchange={(e) => setOsNeedsArtifact('install', e.currentTarget.checked)}
				/>
				<span class="xs">Stage $LAB_ARTIFACT</span>
			</label>
		</div>
		<textarea
			id="hk-install"
			class="input mono"
			rows="4"
			disabled={readOnly}
			value={curOsSpec.install?.script ?? ''}
			oninput={(e) => setOsHookScript('install', e.currentTarget.value)}></textarea>
	</div>

	<div class="field">
		<label class="label" for="hk-health">Health check script</label>
		<textarea
			id="hk-health"
			class="input mono"
			rows="3"
			disabled={readOnly}
			value={curOsSpec.health_check?.script ?? ''}
			oninput={(e) => setOsHookScript('health_check', e.currentTarget.value)}></textarea>
	</div>

	<div class="field">
		<label class="label" for="hk-uninst">Uninstall script</label>
		<textarea
			id="hk-uninst"
			class="input mono"
			rows="3"
			disabled={readOnly}
			value={curOsSpec.uninstall?.script ?? ''}
			oninput={(e) => setOsHookScript('uninstall', e.currentTarget.value)}></textarea>
	</div>

	<div class="field">
		<label class="label" for="hk-gen">
			Pre-image generalize script <span class="opt">(optional)</span>
		</label>
		<textarea
			id="hk-gen"
			class="input mono"
			rows="2"
			disabled={readOnly}
			value={curOsSpec.pre_image_generalize?.script ?? ''}
			oninput={(e) => setOsHookScript('pre_image_generalize', e.currentTarget.value)}></textarea>
	</div>

	<div class="field">
		<label class="label" for="hk-logs">
			Log root directories <span class="opt">(one per line)</span>
		</label>
		<textarea
			id="hk-logs"
			class="input mono"
			rows="2"
			disabled={readOnly}
			value={(curOsSpec.logs?.paths ?? []).map((p) => p.root).join('\n')}
			oninput={(e) => setLogsPathsText(e.currentTarget.value)}
			placeholder="/var/log/my-agent"></textarea>
	</div>
{:else if curOsSpec.mode === 'guided'}
	<div class="field">
		<label class="label" for="hk-guided">
			Guided Markdown steps <span class="opt">(separate steps with a line containing ---)</span>
		</label>
		<textarea
			id="hk-guided"
			class="input mono"
			rows="6"
			disabled={readOnly}
			value={(curOsSpec.guided?.steps ?? []).join('\n---\n')}
			oninput={(e) => setGuidedStepsText(e.currentTarget.value)}
			placeholder="Download the installer from the portal.\n---\nRun the package and verify the service."
		></textarea>
	</div>
{/if}

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
</style>
