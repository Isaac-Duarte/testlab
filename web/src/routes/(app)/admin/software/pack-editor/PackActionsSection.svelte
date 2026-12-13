<script lang="ts">
	// Master-detail Day-2 Actions editor: action list rail, metadata, editable `actions.params`,
	// gliding OS selector, shell & timeout controls, and CodeEditor with env-var chips.
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import type { CodeLanguage, EnvChip } from '#lib/ui/code-editor.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import {
		defaultShellForOs,
		formatCsvList,
		formatEnvInsert,
		parseCsvList,
		scriptLineCount
	} from './pack-manifest.js';

	let {
		manifest = $bindable(),
		readOnly
	}: {
		manifest: PackManifest;
		readOnly: boolean;
	} = $props();

	let selectedIdx = $state(0);
	let osTab = $state<OsFamily>('windows');

	const actions = $derived(manifest.actions ?? []);
	const safeIdx = $derived(actions.length > 0 ? Math.min(selectedIdx, actions.length - 1) : -1);
	const current = $derived<PackActionDef | undefined>(safeIdx >= 0 ? actions[safeIdx] : undefined);
	const currentHook = $derived(current?.os[osTab]);
	const currentShell = $derived<PackShell>(currentHook?.shell ?? defaultShellForOs(osTab));
	const codeLang = $derived<CodeLanguage>(
		currentShell === 'powershell' || currentShell === 'pwsh' ? 'powershell' : 'shell'
	);

	const osOptions = $derived(
		PACK_OSES.map((item) => {
			const has = scriptLineCount(current?.os[item.os]?.script) > 0;
			return {
				value: item.os,
				label: item.label,
				badge: has ? (current?.os[item.os]?.shell ?? defaultShellForOs(item.os)) : undefined
			};
		})
	);

	const envChips = $derived<EnvChip[]>(
		[
			...(current?.params ?? []).map((p) => p.key).filter(Boolean),
			...(manifest.params ?? []).map((p) => p.key).filter(Boolean)
		]
			.filter((k, i, arr) => arr.indexOf(k) === i)
			.map((k) => {
				const envName = `LAB_PARAM_${k.toUpperCase()}`;
				return { label: envName, insert: formatEnvInsert(currentShell, envName) };
			})
	);

	function osCount(act: PackActionDef): number {
		return PACK_OSES.filter((item) => scriptLineCount(act.os[item.os]?.script) > 0).length;
	}

	function commitAction(idx: number, next: PackActionDef) {
		const copy = [...actions];
		copy[idx] = next;
		manifest = { ...manifest, actions: copy };
	}

	function addAction() {
		const next: PackActionDef = {
			slug: '',
			label: '',
			description: '',
			confirm: false,
			requires_installed: true,
			recheck_health: true,
			params: [],
			os: {}
		};
		const nextIdx = actions.length;
		manifest = { ...manifest, actions: [...actions, next] };
		selectedIdx = nextIdx;
	}

	function removeAction(idx: number) {
		manifest = { ...manifest, actions: actions.filter((_, i) => i !== idx) };
		if (selectedIdx >= actions.length - 1) selectedIdx = Math.max(0, actions.length - 2);
	}

	function addActionParam() {
		if (!current || safeIdx < 0) return;
		const nextParam: ParamDef = {
			key: '',
			label: '',
			kind: 'string',
			required: true,
			scrub: false,
			member_visible: true
		};
		commitAction(safeIdx, { ...current, params: [...(current.params ?? []), nextParam] });
	}

	function removeActionParam(pIdx: number) {
		if (!current || safeIdx < 0) return;
		commitAction(safeIdx, {
			...current,
			params: (current.params ?? []).filter((_, i) => i !== pIdx)
		});
	}

	function patchActionHook(
		patch: Partial<{
			script: string;
			shell: PackShell;
			timeout_secs: number | undefined;
			needs_artifact: boolean;
		}>
	) {
		if (!current || safeIdx < 0) return;
		const prev = current.os[osTab] ?? {
			shell: defaultShellForOs(osTab),
			needs_artifact: false,
			script: ''
		};
		const next = { ...prev, ...patch };
		if (next.timeout_secs === undefined) delete next.timeout_secs;
		const nextOs = { ...current.os };
		if (patch.script !== undefined && !patch.script.trim()) {
			delete nextOs[osTab];
		} else {
			nextOs[osTab] = next;
		}
		commitAction(safeIdx, { ...current, os: nextOs });
	}
</script>

{#if actions.length === 0}
	<div class="card pad stack g-12" style="align-items:flex-start">
		<p class="sm muted">
			No Day-2 actions defined. Actions appear as one-click maintenance buttons on the Machine
			Software tab.
		</p>
		{#if !readOnly}
			<button type="button" class="btn btn-sec btn-sm" onclick={addAction}>
				<Icon name="plus" size={14} />Add action
			</button>
		{/if}
	</div>
{:else}
	<div class="mobile-rail-select field">
		<label class="label" for="mob-act-sel">Action</label>
		<select
			id="mob-act-sel"
			class="input"
			value={String(safeIdx)}
			onchange={(e) => (selectedIdx = Number(e.currentTarget.value))}
		>
			{#each actions as act, idx (idx)}
				<option value={String(idx)}>
					{act.label || act.slug || `Action #${idx + 1}`} ({osCount(act)} OS)
				</option>
			{/each}
		</select>
	</div>

	<div class="split-ws">
		<nav class="rail" aria-label="Pack actions">
			{#each actions as act, idx (idx)}
				{@const pCount = act.params?.length ?? 0}
				<button
					type="button"
					class="rail-item"
					aria-current={safeIdx === idx ? 'true' : undefined}
					onclick={() => (selectedIdx = idx)}
				>
					<span>{act.label || act.slug || `Action #${idx + 1}`}</span>
					<span class="rail-sub mono">
						{pCount > 0 ? `${pCount} ${pCount === 1 ? 'param' : 'params'} · ` : ''}{osCount(act)} OS
					</span>
				</button>
			{/each}
			{#if !readOnly}
				<button type="button" class="btn btn-sec btn-sm add-rail-btn" onclick={addAction}>
					<Icon name="plus" size={14} />Add action
				</button>
			{/if}
		</nav>

		{#if current}
			<div class="card pad stack g-14 min-0">
				<div class="between">
					<h2 class="sec-title">{current.label || `Action #${safeIdx + 1}`}</h2>
					{#if !readOnly}
						<button type="button" class="btn btn-red btn-sm" onclick={() => removeAction(safeIdx)}>
							Remove action
						</button>
					{/if}
				</div>

				<div class="two-col">
					<div class="field">
						<label class="label" for="a-slug">Slug</label>
						<input
							id="a-slug"
							class="input sm mono"
							required
							disabled={readOnly}
							bind:value={current.slug}
							placeholder="restart"
						/>
					</div>
					<div class="field">
						<label class="label" for="a-lbl">Label</label>
						<input
							id="a-lbl"
							class="input sm"
							required
							disabled={readOnly}
							bind:value={current.label}
							placeholder="Restart agent"
						/>
					</div>
				</div>

				<div class="field">
					<label class="label" for="a-desc">Description</label>
					<input
						id="a-desc"
						class="input sm"
						disabled={readOnly}
						bind:value={current.description}
					/>
				</div>

				<div class="row g-16">
					<label class="check">
						<input type="checkbox" disabled={readOnly} bind:checked={current.confirm} />
						<span class="xs">Confirm before running</span>
					</label>
					<label class="check">
						<input type="checkbox" disabled={readOnly} bind:checked={current.requires_installed} />
						<span class="xs">Requires installed</span>
					</label>
					<label class="check">
						<input type="checkbox" disabled={readOnly} bind:checked={current.recheck_health} />
						<span class="xs">Recheck health after</span>
					</label>
				</div>

				<!-- Editable Action Parameters (`[[actions.params]]`) -->
				<div class="subcard stack g-10">
					<div class="between">
						<span class="sm semi">Action parameters ({current.params?.length ?? 0})</span>
						{#if !readOnly}
							<button type="button" class="btn btn-sec btn-sm" onclick={addActionParam}>
								<Icon name="plus" size={14} />Add param
							</button>
						{/if}
					</div>
					{#each current.params ?? [] as p, pIdx (pIdx)}
						<div class="param-row stack g-8">
							<div class="three-col">
								<div class="field">
									<label class="label" for="ap-key-{pIdx}">Key</label>
									<input
										id="ap-key-{pIdx}"
										class="input sm mono"
										required
										disabled={readOnly}
										bind:value={p.key}
										placeholder="level"
									/>
								</div>
								<div class="field">
									<label class="label" for="ap-lbl-{pIdx}">Label</label>
									<input
										id="ap-lbl-{pIdx}"
										class="input sm"
										required
										disabled={readOnly}
										bind:value={p.label}
										placeholder="Log level"
									/>
								</div>
								<div class="field">
									<label class="label" for="ap-kind-{pIdx}">Kind</label>
									<select
										id="ap-kind-{pIdx}"
										class="input sm"
										disabled={readOnly}
										bind:value={p.kind}
									>
										<option value="string">string</option>
										<option value="enum">enum</option>
										<option value="bool">bool</option>
										<option value="int">int</option>
									</select>
								</div>
							</div>
							<div class="two-col">
								{#if p.kind === 'enum'}
									<div class="field">
										<label class="label" for="ap-vals-{pIdx}">Values (comma-separated)</label>
										<input
											id="ap-vals-{pIdx}"
											class="input sm mono"
											disabled={readOnly}
											value={formatCsvList(p.values)}
											oninput={(e) => {
												const list = parseCsvList(e.currentTarget.value);
												p.values = list.length > 0 ? list : undefined;
											}}
											placeholder="info, debug"
										/>
									</div>
								{/if}
								<div class="field">
									<label class="label" for="ap-def-{pIdx}">
										Default <span class="opt">(optional)</span>
									</label>
									<input
										id="ap-def-{pIdx}"
										class="input sm mono"
										disabled={readOnly}
										value={typeof p.default === 'string' ||
										typeof p.default === 'number' ||
										typeof p.default === 'boolean'
											? String(p.default)
											: ''}
										oninput={(e) => {
											const raw = e.currentTarget.value;
											if (!raw) delete p.default;
											else if (p.kind === 'bool') p.default = raw === 'true';
											else if (p.kind === 'int' && Number.isFinite(Number(raw)))
												p.default = Number(raw);
											else p.default = raw;
										}}
									/>
								</div>
							</div>
							<div class="between">
								<label class="check">
									<input type="checkbox" disabled={readOnly} bind:checked={p.required} />
									<span class="xs">Required</span>
								</label>
								{#if !readOnly}
									<button
										type="button"
										class="btn btn-red btn-sm"
										onclick={() => removeActionParam(pIdx)}
									>
										Remove param
									</button>
								{/if}
							</div>
						</div>
					{:else}
						<span class="xs muted">No parameters — runs immediately when clicked.</span>
					{/each}
				</div>

				<!-- Per-OS Action Script -->
				<div class="stack g-10">
					<div class="between">
						<Segmented bind:value={osTab} options={osOptions} label="Action operating system" />
						<div class="row g-8">
							<label class="xs muted" for="act-shell">Shell</label>
							<select
								id="act-shell"
								class="input sm mono"
								style="width:auto"
								disabled={readOnly}
								value={currentShell}
								onchange={(e) => patchActionHook({ shell: e.currentTarget.value as PackShell })}
							>
								<option value="powershell">powershell</option>
								<option value="pwsh">pwsh</option>
								<option value="sh">sh</option>
								<option value="bash">bash</option>
							</select>
							<label class="xs muted" for="act-timeout">Timeout</label>
							<input
								id="act-timeout"
								class="input sm mono num"
								style="width:72px"
								type="number"
								min="1"
								max="3600"
								disabled={readOnly}
								value={currentHook?.timeout_secs ?? ''}
								placeholder="120"
								oninput={(e) => {
									const raw = e.currentTarget.value.trim();
									const n = Number(raw);
									patchActionHook({
										timeout_secs: raw === '' || !Number.isFinite(n) ? undefined : Math.trunc(n)
									});
								}}
							/>
							<span class="xs muted">sec</span>
						</div>
					</div>

					<CodeEditor
						value={currentHook?.script ?? ''}
						language={codeLang}
						{readOnly}
						label="{current.label || 'Action'} script for {osTab}"
						headerLabel={codeLang === 'powershell' ? 'PowerShell' : 'POSIX shell'}
						{envChips}
						minHeight="220px"
						placeholder="# Leave blank if this action does not apply to this platform"
						onchange={(next: string) => patchActionHook({ script: next })}
					/>
				</div>
			</div>
		{/if}
	</div>
{/if}

<style>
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
	.rail-sub {
		font-size: 11.5px;
		font-weight: 400;
		color: var(--muted-foreground);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.add-rail-btn {
		margin-top: 6px;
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
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr));
		gap: 12px;
	}
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(150px, 100%), 1fr));
		gap: 10px;
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.param-row {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		background: var(--card);
	}
</style>
