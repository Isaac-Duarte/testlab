<script lang="ts">
	// Complete 3-part Log Collection editor for one OS:
	// 1. Declarative guest directory rules (`[[logs.paths]]`)
	// 2. Native OS log collector (Windows Event Log, systemd journald, or macOS Unified Log)
	// 3. Optional custom log collector script (`$LAB_BUNDLE_DIR/custom/`)
	import type { JournaldLogSpec } from '#lib/api/types/JournaldLogSpec.js';
	import type { LogCollectorSpec } from '#lib/api/types/LogCollectorSpec.js';
	import type { LogPathRule } from '#lib/api/types/LogPathRule.js';
	import type { MacOsUnifiedLogSpec } from '#lib/api/types/MacOsUnifiedLogSpec.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { WindowsEventLogSpec } from '#lib/api/types/WindowsEventLogSpec.js';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import type { CodeLanguage, EnvChip } from '#lib/ui/code-editor.js';
	import Icon from '#lib/ui/Icon.svelte';
	import { formatCsvList, parseCsvList } from './pack-manifest.js';

	let {
		osTab,
		shell,
		logs,
		envChips,
		readOnly,
		onchange
	}: {
		osTab: OsFamily;
		shell: PackShell;
		logs: LogCollectorSpec | undefined;
		envChips: EnvChip[];
		readOnly: boolean;
		onchange: (next: LogCollectorSpec | undefined) => void;
	} = $props();

	let expandedRule = $state<number | null>(null);

	const paths = $derived(logs?.paths ?? []);
	const winEv = $derived(logs?.native?.windows_event_log);
	const journald = $derived(logs?.native?.journald);
	const macUnified = $derived(logs?.native?.macos_unified_log);
	const customScript = $derived(logs?.script);
	const codeLang = $derived<CodeLanguage>(
		shell === 'powershell' || shell === 'pwsh' ? 'powershell' : 'shell'
	);

	function emit(next: LogCollectorSpec) {
		const hasPaths = (next.paths?.length ?? 0) > 0;
		const hasNative = Boolean(
			next.native?.windows_event_log || next.native?.journald || next.native?.macos_unified_log
		);
		const hasScript = Boolean(next.script && next.script.script.trim());
		if (!hasPaths && !hasNative && !hasScript) {
			onchange(undefined);
			return;
		}
		onchange(next);
	}

	function addPathRule() {
		const nextRule: LogPathRule = {
			root: osTab === 'windows' ? 'C:\\ProgramData\\' : '/var/log/',
			extensions: ['.log', '.txt'],
			include_rotated: true
		};
		emit({ ...(logs ?? {}), paths: [...paths, nextRule] });
		expandedRule = paths.length;
	}

	function updatePathRule(idx: number, patch: Partial<LogPathRule>) {
		const next = paths.map((r, i) => (i === idx ? { ...r, ...patch } : r));
		emit({ ...(logs ?? {}), paths: next });
	}

	function removePathRule(idx: number) {
		const next = paths.filter((_, i) => i !== idx);
		if (expandedRule === idx) expandedRule = null;
		emit({ ...(logs ?? {}), paths: next });
	}

	function toggleWinEventLog(on: boolean) {
		const native = { ...(logs?.native ?? {}) };
		if (on) {
			native.windows_event_log = {
				output_file: 'Event Log/events.txt',
				providers: [],
				log_name_globs: [],
				max_events_per_source: 2500
			};
		} else {
			delete native.windows_event_log;
		}
		emit({ ...(logs ?? {}), native });
	}

	function patchWinEventLog(patch: Partial<WindowsEventLogSpec>) {
		if (!winEv) return;
		emit({
			...(logs ?? {}),
			native: { ...(logs?.native ?? {}), windows_event_log: { ...winEv, ...patch } }
		});
	}

	function toggleJournald(on: boolean) {
		const native = { ...(logs?.native ?? {}) };
		if (on) {
			native.journald = { unit_patterns: [], max_lines_per_unit: 50000 };
		} else {
			delete native.journald;
		}
		emit({ ...(logs ?? {}), native });
	}

	function patchJournald(patch: Partial<JournaldLogSpec>) {
		if (!journald) return;
		emit({
			...(logs ?? {}),
			native: { ...(logs?.native ?? {}), journald: { ...journald, ...patch } }
		});
	}

	function toggleMacUnified(on: boolean) {
		const native = { ...(logs?.native ?? {}) };
		if (on) {
			native.macos_unified_log = {
				output_file: 'Unified Log/unified.log',
				predicate: '',
				last: '24h',
				max_bytes: 20 * 1024 * 1024
			};
		} else {
			delete native.macos_unified_log;
		}
		emit({ ...(logs ?? {}), native });
	}

	function patchMacUnified(patch: Partial<MacOsUnifiedLogSpec>) {
		if (!macUnified) return;
		emit({
			...(logs ?? {}),
			native: { ...(logs?.native ?? {}), macos_unified_log: { ...macUnified, ...patch } }
		});
	}

	function toggleCustomScript(on: boolean) {
		if (on) {
			emit({
				...(logs ?? {}),
				script: {
					needs_artifact: false,
					timeout_secs: 120,
					script:
						osTab === 'windows'
							? '# Write extra diagnostic files to $env:LAB_BUNDLE_DIR\\custom\n'
							: '# Write extra diagnostic files to "$LAB_BUNDLE_DIR/custom"\n'
				}
			});
		} else {
			const rest = { ...(logs ?? {}) };
			delete rest.script;
			emit(rest);
		}
	}

	function setCustomScriptBody(script: string) {
		emit({
			...(logs ?? {}),
			script: {
				...(customScript ?? { needs_artifact: false, timeout_secs: 120 }),
				script
			}
		});
	}
</script>

<div class="stack g-16">
	<!-- Layer 1: Guest directory path rules -->
	<div class="stack g-10">
		<div class="between">
			<div>
				<h3 class="sub-h">Log files &amp; directories</h3>
				<p class="xs muted">
					Guest directories collected in addition to <code class="mono">$LAB_LOG_DIR</code>.
				</p>
			</div>
			{#if !readOnly}
				<button type="button" class="btn btn-sec btn-sm" onclick={addPathRule}>
					<Icon name="plus" size={14} />Add path rule
				</button>
			{/if}
		</div>

		{#if paths.length === 0}
			<p class="xs muted">No custom directories configured yet.</p>
		{:else}
			<div class="stack g-8">
				<div class="rule-headers xs muted" aria-hidden="true">
					<span>Directory path</span>
					<span>Extensions</span>
					<span></span>
				</div>
				{#each paths as rule, idx (idx)}
					<div class="rule-card stack g-8">
						<div class="rule-row">
							<div class="rule-field">
								<label class="rule-mobile-lbl xs muted" for="log-root-{idx}">Directory path</label>
								<input
									id="log-root-{idx}"
									class="input sm mono"
									disabled={readOnly}
									value={rule.root}
									oninput={(e) => updatePathRule(idx, { root: e.currentTarget.value })}
									placeholder="/var/log/my-agent"
									aria-label="Log root directory {idx + 1}"
								/>
							</div>
							<div class="rule-field">
								<label class="rule-mobile-lbl xs muted" for="log-ext-{idx}">Extensions</label>
								<input
									id="log-ext-{idx}"
									class="input sm mono"
									disabled={readOnly}
									value={formatCsvList(rule.extensions)}
									oninput={(e) => {
										const list = parseCsvList(e.currentTarget.value);
										updatePathRule(idx, { extensions: list.length > 0 ? list : undefined });
									}}
									placeholder=".log, .txt, .json"
									aria-label="Extensions for rule {idx + 1}"
								/>
							</div>
							<div class="row g-8">
								<label class="check">
									<input
										type="checkbox"
										disabled={readOnly}
										checked={rule.include_rotated}
										onchange={(e) =>
											updatePathRule(idx, { include_rotated: e.currentTarget.checked })}
									/>
									<span class="xs">Rotated</span>
								</label>
								<button
									type="button"
									class="btn btn-gh btn-sm"
									onclick={() => (expandedRule = expandedRule === idx ? null : idx)}
								>
									{expandedRule === idx ? 'Less' : 'Filters'}
								</button>
								{#if !readOnly}
									<button
										type="button"
										class="btn btn-red btn-sm"
										onclick={() => removePathRule(idx)}
									>
										Remove
									</button>
								{/if}
							</div>
						</div>
						{#if expandedRule === idx || rule.max_depth !== undefined || rule.path_regex}
							<div class="two-col">
								<div class="field">
									<label class="label" for="lr-depth-{idx}">
										Max depth <span class="opt">(optional)</span>
									</label>
									<input
										id="lr-depth-{idx}"
										class="input sm mono num"
										type="number"
										min="1"
										max="32"
										disabled={readOnly}
										value={rule.max_depth ?? ''}
										oninput={(e) => {
											const raw = e.currentTarget.value.trim();
											const n = Number(raw);
											updatePathRule(idx, {
												max_depth: raw === '' || !Number.isFinite(n) ? undefined : Math.trunc(n)
											});
										}}
									/>
								</div>
								<div class="field">
									<label class="label" for="lr-re-{idx}">
										Path regex <span class="opt">(optional)</span>
									</label>
									<input
										id="lr-re-{idx}"
										class="input sm mono"
										disabled={readOnly}
										value={rule.path_regex ?? ''}
										oninput={(e) =>
											updatePathRule(idx, {
												path_regex: e.currentTarget.value.trim() || undefined
											})}
										placeholder="(?i)my-agent"
									/>
								</div>
							</div>
						{/if}
					</div>
				{/each}
			</div>
		{/if}
	</div>

	<!-- Layer 2: OS-native log source -->
	<div class="subcard stack g-12">
		{#if osTab === 'windows'}
			<div class="between">
				<div>
					<h3 class="sub-h">Windows Event Log</h3>
					<p class="xs muted">Export matching Windows event providers and MSI install events.</p>
				</div>
				<label class="check">
					<input
						type="checkbox"
						disabled={readOnly}
						checked={Boolean(winEv)}
						onchange={(e) => toggleWinEventLog(e.currentTarget.checked)}
					/>
					<span class="sm">Enabled</span>
				</label>
			</div>
			{#if winEv}
				<div class="ev-top">
					<div class="field">
						<label class="label" for="ev-out">Output file</label>
						<input
							id="ev-out"
							class="input sm mono"
							disabled={readOnly}
							value={winEv.output_file}
							oninput={(e) => patchWinEventLog({ output_file: e.currentTarget.value })}
						/>
					</div>
					<div class="field">
						<label class="label" for="ev-max">Max events / source</label>
						<input
							id="ev-max"
							class="input sm mono num"
							type="number"
							min="1"
							disabled={readOnly}
							value={winEv.max_events_per_source}
							oninput={(e) => {
								const n = Number(e.currentTarget.value);
								if (Number.isFinite(n) && n > 0) {
									patchWinEventLog({ max_events_per_source: Math.trunc(n) });
								}
							}}
						/>
					</div>
				</div>
				<div class="field">
					<label class="label" for="ev-prov">Providers (comma-separated)</label>
					<input
						id="ev-prov"
						class="input sm mono"
						disabled={readOnly}
						value={formatCsvList(winEv.providers)}
						oninput={(e) => patchWinEventLog({ providers: parseCsvList(e.currentTarget.value) })}
						placeholder="SIP Agent, ControlUp Agent Manager"
					/>
				</div>
				<div class="two-col">
					<div class="field">
						<label class="label" for="ev-globs">Log name globs</label>
						<input
							id="ev-globs"
							class="input sm mono"
							disabled={readOnly}
							value={formatCsvList(winEv.log_name_globs)}
							oninput={(e) =>
								patchWinEventLog({ log_name_globs: parseCsvList(e.currentTarget.value) })}
							placeholder="*ControlUp*, *SIP*"
						/>
					</div>
					<div class="field">
						<label class="label" for="ev-msi">
							MSI match regex <span class="opt">(optional)</span>
						</label>
						<input
							id="ev-msi"
							class="input sm mono"
							disabled={readOnly}
							value={winEv.msi_match_regex ?? ''}
							oninput={(e) =>
								patchWinEventLog({ msi_match_regex: e.currentTarget.value.trim() || undefined })}
							placeholder="(?i)controlup|sip"
						/>
					</div>
				</div>
			{/if}
		{:else if osTab === 'linux'}
			<div class="between">
				<div>
					<h3 class="sub-h">systemd journald</h3>
					<p class="xs muted">Capture journal entries for matching systemd units.</p>
				</div>
				<label class="check">
					<input
						type="checkbox"
						disabled={readOnly}
						checked={Boolean(journald)}
						onchange={(e) => toggleJournald(e.currentTarget.checked)}
					/>
					<span class="sm">Enabled</span>
				</label>
			</div>
			{#if journald}
				<div class="ev-top">
					<div class="field">
						<label class="label" for="jd-units">Unit patterns (comma-separated)</label>
						<input
							id="jd-units"
							class="input sm mono"
							disabled={readOnly}
							value={formatCsvList(journald.unit_patterns)}
							oninput={(e) => patchJournald({ unit_patterns: parseCsvList(e.currentTarget.value) })}
							placeholder="*controlup*, *avacee*"
						/>
					</div>
					<div class="field">
						<label class="label" for="jd-max">Max lines / unit</label>
						<input
							id="jd-max"
							class="input sm mono num"
							type="number"
							min="1"
							disabled={readOnly}
							value={journald.max_lines_per_unit}
							oninput={(e) => {
								const n = Number(e.currentTarget.value);
								if (Number.isFinite(n) && n > 0) {
									patchJournald({ max_lines_per_unit: Math.trunc(n) });
								}
							}}
						/>
					</div>
				</div>
			{/if}
		{:else}
			<div class="between">
				<div>
					<h3 class="sub-h">macOS Unified Log</h3>
					<p class="xs muted">
						Query the macOS unified logging system using an NSPredicate filter.
					</p>
				</div>
				<label class="check">
					<input
						type="checkbox"
						disabled={readOnly}
						checked={Boolean(macUnified)}
						onchange={(e) => toggleMacUnified(e.currentTarget.checked)}
					/>
					<span class="sm">Enabled</span>
				</label>
			</div>
			{#if macUnified}
				<div class="three-col">
					<div class="field">
						<label class="label" for="mac-out">Output file</label>
						<input
							id="mac-out"
							class="input sm mono"
							disabled={readOnly}
							value={macUnified.output_file}
							oninput={(e) => patchMacUnified({ output_file: e.currentTarget.value })}
						/>
					</div>
					<div class="field">
						<label class="label" for="mac-last">Lookback</label>
						<input
							id="mac-last"
							class="input sm mono"
							disabled={readOnly}
							value={macUnified.last}
							oninput={(e) => patchMacUnified({ last: e.currentTarget.value })}
							placeholder="24h"
						/>
					</div>
					<div class="field">
						<label class="label" for="mac-mb">Max size (MiB)</label>
						<input
							id="mac-mb"
							class="input sm mono num"
							type="number"
							min="1"
							disabled={readOnly}
							value={Math.round(macUnified.max_bytes / (1024 * 1024))}
							oninput={(e) => {
								const n = Number(e.currentTarget.value);
								if (Number.isFinite(n) && n > 0) {
									patchMacUnified({ max_bytes: Math.trunc(n) * 1024 * 1024 });
								}
							}}
						/>
					</div>
				</div>
				<div class="field">
					<label class="label" for="mac-pred">Predicate</label>
					<input
						id="mac-pred"
						class="input sm mono"
						disabled={readOnly}
						value={macUnified.predicate}
						oninput={(e) => patchMacUnified({ predicate: e.currentTarget.value })}
						placeholder="subsystem CONTAINS[c] &quot;my-agent&quot;"
					/>
				</div>
			{/if}
		{/if}
	</div>

	<!-- Layer 3: Optional custom log collector script -->
	<div class="subcard stack g-10">
		<div class="between">
			<div>
				<h3 class="sub-h">Custom collector script</h3>
				<p class="xs muted">
					Optional script writing extra files into <code class="mono">
						$LAB_BUNDLE_DIR/custom/
					</code>.
				</p>
			</div>
			<label class="check">
				<input
					type="checkbox"
					disabled={readOnly}
					checked={Boolean(customScript)}
					onchange={(e) => toggleCustomScript(e.currentTarget.checked)}
				/>
				<span class="sm">Enable</span>
			</label>
		</div>
		{#if customScript}
			<CodeEditor
				value={customScript.script}
				language={codeLang}
				{readOnly}
				label="Custom log collector script"
				headerLabel={codeLang === 'powershell' ? 'PowerShell' : 'POSIX shell'}
				{envChips}
				minHeight="160px"
				onchange={setCustomScriptBody}
			/>
		{/if}
	</div>
</div>

<style>
	.sub-h {
		font-size: 13.5px;
		font-weight: 600;
		margin: 0;
	}
	.rule-card {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.rule-headers {
		display: grid;
		grid-template-columns: minmax(180px, 1.65fr) minmax(130px, 1fr) 172px;
		gap: 8px;
		padding: 0 12px;
	}
	.rule-field {
		display: flex;
		flex-direction: column;
		gap: 4px;
		min-width: 0;
	}
	.rule-mobile-lbl {
		display: none;
	}
	.rule-row {
		display: grid;
		grid-template-columns: minmax(180px, 1.65fr) minmax(130px, 1fr) auto;
		gap: 8px;
		align-items: center;
	}
	@media (max-width: 720px) {
		.rule-headers {
			display: none;
		}
		.rule-mobile-lbl {
			display: block;
		}
		.rule-row {
			grid-template-columns: 1fr;
		}
	}
	.ev-top {
		display: grid;
		grid-template-columns: minmax(0, 1fr) 160px;
		gap: 12px;
	}
	@media (max-width: 560px) {
		.ev-top {
			grid-template-columns: 1fr;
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
		gap: 12px;
	}
	.subcard {
		padding: 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
