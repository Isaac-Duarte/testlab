<script lang="ts">
	// Full-page per-OS implementation workspace: gliding OS selector, top-level Mode & Shell,
	// left navigation rail (collapses to <select> on mobile), and tall CodeEditor/Artifact/Logs/Guided canvas.
	import type { LogCollectorSpec } from '#lib/api/types/LogCollectorSpec.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { PackMode } from '#lib/api/types/PackMode.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import type { CodeLanguage, EnvChip } from '#lib/ui/code-editor.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import PackArtifactCard from './PackArtifactCard.svelte';
	import PackLogsEditor from './PackLogsEditor.svelte';
	import {
		artifactSummary,
		defaultArtifactSpec,
		defaultOsSpec,
		defaultShellForOs,
		formatEnvInsert,
		hookSummary,
		logsSummary,
		packHookEnvVars,
		shortModeBadge,
		type ArtifactPatch,
		type OsHookKey,
		type OsSectionKey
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

	let section = $state<OsSectionKey>('install');
	let previewGuided = $state(false);

	function ensureOsSpec(os: OsFamily): OsPackSpec {
		const existing = manifest.os[os];
		if (existing) return existing;
		const created = defaultOsSpec(os);
		manifest.os[os] = created;
		return created;
	}

	const curOsSpec = $derived.by((): OsPackSpec => manifest.os[osTab] ?? defaultOsSpec(osTab));
	const curOsLabel = $derived(PACK_OSES.find((o) => o.os === osTab)?.label ?? osTab);
	const curShell = $derived<PackShell>(curOsSpec.shell ?? defaultShellForOs(osTab));
	const isCached = $derived(Boolean(pack?.artifacts.some((a) => a.os === osTab)));

	const osOptions = $derived(
		PACK_OSES.map((item) => ({
			value: item.os,
			label: item.label,
			badge: shortModeBadge(manifest.os[item.os]?.mode)
		}))
	);

	const hookMeta: Record<OsHookKey, { title: string; subtitle: string; defaultTimeout: number }> = {
		install: {
			title: 'Install script',
			subtitle: 'Runs inside the guest during installation. Exit 0 on success.',
			defaultTimeout: 1200
		},
		health_check: {
			title: 'Health check script',
			subtitle:
				'Exit 0 healthy, 1 unhealthy, 3 not installed. Write optional JSON to LAB_RESULT_FILE.',
			defaultTimeout: 60
		},
		uninstall: {
			title: 'Uninstall script',
			subtitle: 'Removes the software cleanly from the guest.',
			defaultTimeout: 600
		},
		pre_image_generalize: {
			title: 'Pre-image generalize script',
			subtitle: 'Optional cleanup run during Make base image before OS generalization.',
			defaultTimeout: 120
		}
	};

	const railItems = $derived.by((): { id: OsSectionKey; label: string; sub: string }[] => {
		const steps = curOsSpec.guided?.steps?.length ?? 0;
		return [
			{
				id: 'artifact',
				label: 'Installer & caching',
				sub: artifactSummary(curOsSpec, isCached)
			},
			{
				id: 'install',
				label: 'Install',
				sub: hookSummary(curOsSpec.install, true)
			},
			{
				id: 'health_check',
				label: 'Health check',
				sub: hookSummary(curOsSpec.health_check)
			},
			{
				id: 'uninstall',
				label: 'Uninstall',
				sub: hookSummary(curOsSpec.uninstall)
			},
			{
				id: 'pre_image_generalize',
				label: 'Pre-image generalize',
				sub: hookSummary(curOsSpec.pre_image_generalize)
			},
			{
				id: 'logs',
				label: 'Log collection',
				sub: logsSummary(curOsSpec)
			},
			{
				id: 'guided',
				label: 'Guided checklist',
				sub:
					steps > 0
						? `${steps} ${steps === 1 ? 'step' : 'steps'}${curOsSpec.mode === 'automatic' ? ' (fallback)' : ''}`
						: 'Not configured'
			}
		];
	});

	const isHookSection = $derived(
		section === 'install' ||
			section === 'health_check' ||
			section === 'uninstall' ||
			section === 'pre_image_generalize'
	);

	const activeHookKey = $derived<OsHookKey>(isHookSection ? (section as OsHookKey) : 'install');
	const activeHook = $derived(curOsSpec[activeHookKey]);
	const effectiveHookShell = $derived<PackShell>(activeHook?.shell ?? curShell);
	const codeLang = $derived<CodeLanguage>(
		effectiveHookShell === 'powershell' || effectiveHookShell === 'pwsh' ? 'powershell' : 'shell'
	);
	const envChips = $derived<EnvChip[]>(
		packHookEnvVars(manifest, osTab, section === 'logs' ? 'logs' : activeHookKey).map((name) => ({
			label: name,
			insert: formatEnvInsert(effectiveHookShell, name)
		}))
	);

	function commitOsSpec(spec: OsPackSpec) {
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsMode(mode: PackMode) {
		const spec = ensureOsSpec(osTab);
		spec.mode = mode;
		commitOsSpec(spec);
		if (mode === 'guided') section = 'guided';
		else if (mode === 'automatic' && section === 'guided') section = 'install';
	}

	function setOsShell(shell: PackShell) {
		const spec = ensureOsSpec(osTab);
		spec.shell = shell;
		commitOsSpec(spec);
	}

	function patchHook(
		hook: OsHookKey,
		patch: Partial<{
			script: string;
			shell: PackShell | undefined;
			timeout_secs: number | undefined;
			post_check_wait_secs: number | undefined;
			needs_artifact: boolean;
		}>
	) {
		const spec = ensureOsSpec(osTab);
		const prev = spec[hook] ?? {
			needs_artifact: hook === 'install',
			script: ''
		};
		const next = { ...prev, ...patch };
		if (next.shell === undefined) delete next.shell;
		if (next.timeout_secs === undefined) delete next.timeout_secs;
		if (next.post_check_wait_secs === undefined) delete next.post_check_wait_secs;
		if (!next.script.trim() && patch.script !== undefined) {
			delete spec[hook];
		} else {
			spec[hook] = next;
		}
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

	function setOsLogs(nextLogs: LogCollectorSpec | undefined) {
		const spec = ensureOsSpec(osTab);
		if (!nextLogs) delete spec.logs;
		else spec.logs = nextLogs;
		commitOsSpec(spec);
	}

	function setGuidedSteps(steps: string[]) {
		const spec = ensureOsSpec(osTab);
		if (steps.length === 0) delete spec.guided;
		else spec.guided = { steps };
		commitOsSpec(spec);
	}

	function addGuidedStep() {
		setGuidedSteps([...(curOsSpec.guided?.steps ?? []), '']);
	}

	function updateGuidedStep(idx: number, text: string) {
		const next = [...(curOsSpec.guided?.steps ?? [])];
		next[idx] = text;
		setGuidedSteps(next);
	}

	function moveGuidedStep(idx: number, delta: -1 | 1) {
		const steps = [...(curOsSpec.guided?.steps ?? [])];
		const target = idx + delta;
		if (target < 0 || target >= steps.length) return;
		const item = steps[idx]!;
		steps[idx] = steps[target]!;
		steps[target] = item;
		setGuidedSteps(steps);
	}

	function removeGuidedStep(idx: number) {
		setGuidedSteps((curOsSpec.guided?.steps ?? []).filter((_, i) => i !== idx));
	}
</script>

<div class="stack g-14">
	<!-- Top Platform Bar: Gliding OS picker + promoted Mode & Default Shell -->
	<div class="between">
		<Segmented
			bind:value={osTab}
			options={osOptions}
			label="Operating system"
			onchange={(next: OsFamily) => {
				const mode = manifest.os[next]?.mode;
				if (mode === 'guided') section = 'guided';
				else if (section === 'guided' && mode === 'automatic') section = 'install';
			}}
		/>

		<div class="row g-10">
			<div class="inline-ctrl">
				<label class="xs muted" for="top-os-mode">Mode</label>
				<select
					id="top-os-mode"
					class="input sm"
					disabled={readOnly}
					value={curOsSpec.mode}
					onchange={(e) => setOsMode(e.currentTarget.value as PackMode)}
				>
					<option value="automatic">Automatic</option>
					<option value="guided">Guided checklist</option>
					<option value="off">Off</option>
				</select>
			</div>
			{#if curOsSpec.mode !== 'off'}
				<div class="inline-ctrl">
					<label class="xs muted" for="top-os-shell">Shell</label>
					<select
						id="top-os-shell"
						class="input sm mono"
						disabled={readOnly}
						value={curShell}
						onchange={(e) => setOsShell(e.currentTarget.value as PackShell)}
					>
						<option value="powershell">powershell</option>
						<option value="pwsh">pwsh</option>
						<option value="sh">sh</option>
						<option value="bash">bash</option>
					</select>
				</div>
			{/if}
		</div>
	</div>

	{#if curOsSpec.mode === 'off'}
		<div class="note info">
			<Icon name="info" />
			<span>
				{curOsLabel} is set to <strong>Off</strong>. Machines running {curOsLabel} won’t see this pack
				in their catalog. Switch Mode above to Automatic or Guided checklist to enable it.
			</span>
		</div>
	{:else}
		<!-- Mobile section picker (replaces 7-row rail below 720px) -->
		<div class="mobile-rail-select field">
			<label class="label" for="mob-os-sec">Section</label>
			<select
				id="mob-os-sec"
				class="input"
				value={section}
				onchange={(e) => (section = e.currentTarget.value as OsSectionKey)}
			>
				{#each railItems as item (item.id)}
					<option value={item.id}>{item.label} ({item.sub})</option>
				{/each}
			</select>
		</div>

		<div class="split-ws">
			<nav class="rail" aria-label="{curOsLabel} sections">
				{#each railItems as item (item.id)}
					{@const dim =
						curOsSpec.mode === 'guided' && item.id !== 'guided' && item.id !== 'artifact'}
					<button
						type="button"
						class="rail-item"
						class:dimmed={dim}
						aria-current={section === item.id ? 'true' : undefined}
						onclick={() => (section = item.id)}
					>
						<span class="rail-lbl">{item.label}</span>
						<span class="rail-sub">{item.sub}</span>
					</button>
				{/each}
			</nav>

			<div class="card pad stack g-14 min-0">
				{#if section === 'artifact'}
					<div>
						<h2 class="sec-title">{curOsLabel} — Installer &amp; caching</h2>
						<p class="xs muted">
							Download URL or uploaded installer staged into <code class="mono">
								$LAB_ARTIFACT
							</code>.
						</p>
					</div>
					<PackArtifactCard {pack} {osTab} spec={curOsSpec} {readOnly} onpatch={setOsArtifact} />
				{:else if section === 'logs'}
					<div>
						<h2 class="sec-title">{curOsLabel} — Log collection</h2>
						<p class="xs muted">
							Collect guest log files, native OS logs, and optional custom collector output into a
							downloadable zip.
						</p>
					</div>
					<PackLogsEditor
						{osTab}
						shell={curShell}
						logs={curOsSpec.logs}
						{envChips}
						{readOnly}
						onchange={setOsLogs}
					/>
				{:else if section === 'guided'}
					<div class="between">
						<div>
							<h2 class="sec-title">{curOsLabel} — Guided checklist</h2>
							<p class="xs muted">
								{curOsSpec.mode === 'automatic'
									? 'Optional fallback checklist used if switched to Guided mode.'
									: 'Markdown steps shown to operators on the Machine Software tab.'}
							</p>
						</div>
						<div class="row g-8">
							<button
								type="button"
								class="btn btn-gh btn-sm"
								onclick={() => (previewGuided = !previewGuided)}
							>
								{previewGuided ? 'Edit Markdown' : 'Preview'}
							</button>
							{#if !readOnly}
								<button type="button" class="btn btn-sec btn-sm" onclick={addGuidedStep}>
									<Icon name="plus" size={14} />Add step
								</button>
							{/if}
						</div>
					</div>

					{#if (curOsSpec.guided?.steps?.length ?? 0) === 0}
						<p class="sm muted">No guided checklist steps defined yet.</p>
					{:else if previewGuided}
						<ol class="stack g-10" style="padding-left:20px;margin:0">
							{#each curOsSpec.guided?.steps ?? [] as step, idx (idx)}
								<li class="subcard">
									<Markdown text={step || '_Empty step_'} class="sm" />
								</li>
							{/each}
						</ol>
					{:else}
						<div class="stack g-10">
							{#each curOsSpec.guided?.steps ?? [] as step, idx (idx)}
								<div class="subcard stack g-8">
									<div class="between">
										<span class="xs muted semi">Step {idx + 1}</span>
										{#if !readOnly}
											<div class="row g-6">
												<button
													type="button"
													class="btn btn-gh btn-sm"
													disabled={idx === 0}
													onclick={() => moveGuidedStep(idx, -1)}
												>
													Move up
												</button>
												<button
													type="button"
													class="btn btn-gh btn-sm"
													disabled={idx === (curOsSpec.guided?.steps?.length ?? 0) - 1}
													onclick={() => moveGuidedStep(idx, 1)}
												>
													Move down
												</button>
												<button
													type="button"
													class="btn btn-red btn-sm"
													onclick={() => removeGuidedStep(idx)}
												>
													Remove
												</button>
											</div>
										{/if}
									</div>
									<textarea
										class="input mono"
										rows="2"
										disabled={readOnly}
										value={step}
										oninput={(e) => updateGuidedStep(idx, e.currentTarget.value)}
										placeholder="Markdown instructions for this step"
										aria-label="Guided step {idx + 1}"></textarea>
								</div>
							{/each}
						</div>
					{/if}
				{:else}
					{@const meta = hookMeta[activeHookKey]}
					<div class="between">
						<div>
							<h2 class="sec-title">{curOsLabel} — {meta.title}</h2>
							<p class="xs muted">{meta.subtitle}</p>
						</div>
						<label class="check">
							<input
								type="checkbox"
								disabled={readOnly}
								checked={activeHook?.needs_artifact ?? activeHookKey === 'install'}
								onchange={(e) =>
									patchHook(activeHookKey, { needs_artifact: e.currentTarget.checked })}
							/>
							<span class="sm">Stage installer file</span>
						</label>
					</div>

					<div class="hook-meta-grid">
						<div class="field">
							<label class="label" for="hk-shell">Shell override</label>
							<select
								id="hk-shell"
								class="input sm mono"
								disabled={readOnly}
								value={activeHook?.shell ?? ''}
								onchange={(e) =>
									patchHook(activeHookKey, {
										shell: (e.currentTarget.value || undefined) as PackShell | undefined
									})}
							>
								<option value="">Inherit ({curShell})</option>
								<option value="powershell">powershell</option>
								<option value="pwsh">pwsh</option>
								<option value="sh">sh</option>
								<option value="bash">bash</option>
							</select>
						</div>
						<div class="field">
							<label class="label" for="hk-timeout">Timeout (secs)</label>
							<input
								id="hk-timeout"
								class="input sm mono num"
								type="number"
								min="1"
								max="7200"
								disabled={readOnly}
								value={activeHook?.timeout_secs ?? ''}
								placeholder={String(meta.defaultTimeout)}
								oninput={(e) => {
									const raw = e.currentTarget.value.trim();
									const n = Number(raw);
									patchHook(activeHookKey, {
										timeout_secs: raw === '' || !Number.isFinite(n) ? undefined : Math.trunc(n)
									});
								}}
							/>
						</div>
						{#if activeHookKey === 'install'}
							<div class="field">
								<label class="label" for="hk-wait">Post-check wait (secs)</label>
								<input
									id="hk-wait"
									class="input sm mono num"
									type="number"
									min="0"
									max="600"
									disabled={readOnly}
									value={activeHook?.post_check_wait_secs ?? ''}
									placeholder="90"
									oninput={(e) => {
										const raw = e.currentTarget.value.trim();
										const n = Number(raw);
										patchHook(activeHookKey, {
											post_check_wait_secs:
												raw === '' || !Number.isFinite(n) ? undefined : Math.trunc(n)
										});
									}}
								/>
							</div>
						{/if}
					</div>

					<CodeEditor
						value={activeHook?.script ?? ''}
						language={codeLang}
						{readOnly}
						label="{curOsLabel} {meta.title}"
						headerLabel={codeLang === 'powershell' ? 'PowerShell' : 'POSIX shell'}
						{envChips}
						minHeight="280px"
						maxHeight="520px"
						placeholder={activeHookKey === 'pre_image_generalize'
							? '# Optional cleanup before saving a base image'
							: '# Enter script body'}
						onchange={(next: string) => patchHook(activeHookKey, { script: next })}
					/>
				{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	.inline-ctrl {
		display: inline-flex;
		align-items: center;
		gap: 8px;
	}
	.inline-ctrl select {
		width: auto;
	}
	.split-ws {
		display: grid;
		grid-template-columns: 210px minmax(0, 1fr);
		gap: 16px;
		align-items: start;
	}
	.rail {
		display: flex;
		flex-direction: column;
		gap: 3px;
		padding: 6px;
		border: 1px solid var(--border);
		border-radius: var(--radius-lg);
		background: var(--card);
	}
	.rail-item {
		position: relative;
		appearance: none;
		border: 1px solid transparent;
		background: transparent;
		color: var(--muted-foreground);
		text-align: left;
		padding: 8px 10px 8px 13px;
		border-radius: var(--radius-sm);
		cursor: pointer;
		display: flex;
		flex-direction: column;
		gap: 2px;
		font: 500 13px/1.25 var(--font-sans);
		transition:
			background var(--duration-fast) var(--ease-snappy),
			color var(--duration-fast) var(--ease-snappy),
			transform var(--duration-instant) var(--ease-snappy);
	}
	.rail-item::before {
		content: '';
		position: absolute;
		left: 2px;
		top: 8px;
		bottom: 8px;
		width: 2.5px;
		border-radius: 9999px;
		background: var(--primary);
		opacity: 0;
		transform: scaleY(0.35);
		transition:
			opacity var(--duration-fast) var(--ease-snappy),
			transform var(--t-mid) var(--ease-spring);
	}
	.rail-item:hover:not([aria-current='true']) {
		background: var(--hover);
		color: var(--foreground);
	}
	.rail-item:active {
		transform: scale(0.985);
	}
	.rail-item[aria-current='true'] {
		background: var(--secondary);
		border-color: var(--border);
		color: var(--foreground);
		font-weight: 600;
	}
	.rail-item[aria-current='true']::before {
		opacity: 1;
		transform: scaleY(1);
	}
	.rail-item.dimmed {
		opacity: 0.48;
	}
	.rail-sub {
		font-size: 11.5px;
		font-weight: 400;
		color: var(--muted-foreground);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.mobile-rail-select {
		display: none;
	}
	@media (max-width: 720px) {
		.split-ws {
			grid-template-columns: 1fr;
		}
		.rail {
			display: none;
		}
		.mobile-rail-select {
			display: flex;
		}
	}
	.hook-meta-grid {
		display: grid;
		grid-template-columns: minmax(150px, 1.2fr) minmax(110px, 1fr) minmax(120px, 1fr);
		gap: 12px;
		align-items: end;
	}
	@media (max-width: 560px) {
		.hook-meta-grid {
			grid-template-columns: 1fr 1fr;
		}
		.hook-meta-grid > :first-child {
			grid-column: 1 / -1;
		}
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
