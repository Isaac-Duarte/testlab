<script lang="ts">
	// Machine page: virtual ACPI battery and AC adapter emulation for Linux and Windows KVM guests.
	// Hardware attaches/detaches while stopped; once attached, charge, AC power, wear/health,
	// cycles, voltage, and battery presence apply live without restarting the guest.
	import { untrack } from 'svelte';
	import { useQueryClient } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { BatteryConfig } from '#lib/api/types/BatteryConfig.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { PatchBatteryRequest } from '#lib/api/types/PatchBatteryRequest.js';
	import type { SetBatteryRequest } from '#lib/api/types/SetBatteryRequest.js';
	import { attempt } from '#lib/data/actions.js';
	import { batteryPresetsQuery, machineBatteryQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import {
		BATTERY_STATES,
		BATTERY_STATE_LABELS,
		DEFAULT_BATTERY_CONFIG,
		DEFAULT_BATTERY_LIMITS,
		computeBatteryHealthPercent,
		computeRemainingCapacityMwh,
		formatInt,
		formatPct,
		formatPowerMw,
		formatVoltageMv,
		matchBatteryPreset,
		validateBatteryDraft
	} from '#lib/domain/battery.js';
	import type { StatusLook } from '#lib/domain/status.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		m,
		canUse,
		revealIndex = 5
	}: { m: Machine; canUse: boolean; revealIndex?: number } = $props();

	const qc = useQueryClient();
	const isMac = $derived(m.os === 'mac_os' || m.provider === 'tart');
	const presetsQ = batteryPresetsQuery();
	const batteryQ = machineBatteryQuery(
		() => m.id,
		() => !m.imported && m.state !== 'archived' && !isMac
	);

	const presets = $derived(presetsQ.data?.presets ?? []);
	const limits = $derived(presetsQ.data?.limits ?? DEFAULT_BATTERY_LIMITS);
	const config = $derived<BatteryConfig>(
		batteryQ.data?.config ?? m.battery ?? DEFAULT_BATTERY_CONFIG
	);
	const hardwareAttached = $derived(
		batteryQ.data?.hardware_attached ?? m.hardware?.battery ?? config.enabled
	);
	const healthPct = $derived(
		batteryQ.data?.health_percent ??
			computeBatteryHealthPercent(config.full_charge_capacity_mwh, config.design_capacity_mwh)
	);
	const remainingMwh = $derived(
		batteryQ.data?.remaining_capacity_mwh ?? computeRemainingCapacityMwh(config)
	);
	const isRunning = $derived(m.state === 'running');

	let editing = $state(false);
	let saving = $state(false);
	let guestHelpOpen = $state(false);
	let draft = $state<BatteryConfig>({ ...DEFAULT_BATTERY_CONFIG });
	let healthDraft = $state(100);

	// Seed the edit form once when opening or switching machines; untrack `config` so live SSE
	// refetches never clobber in-progress user input.
	$effect(() => {
		const machineId = m.id;
		void machineId;
		if (!editing) return;
		const src = untrack(() => config);
		draft = { ...src };
		healthDraft = computeBatteryHealthPercent(
			src.full_charge_capacity_mwh,
			src.design_capacity_mwh
		);
	});

	const summaryLook = $derived.by((): StatusLook => {
		if (!config.enabled) return { tone: 'stop', shape: 'square', label: 'Off' };
		if (!hardwareAttached) return { tone: 'pause', shape: 'bars', label: 'Pending start' };
		if (!config.present) {
			return {
				tone: 'stop',
				shape: 'square',
				label: config.ac_online ? 'AC only' : 'Removed'
			};
		}
		if (config.state === 'critical' || config.charge_percent <= config.low_percent) {
			return { tone: 'err', shape: 'triangle', label: 'Critical' };
		}
		if (config.charge_percent <= config.warning_percent) {
			return { tone: 'pause', shape: 'bars', label: 'Low' };
		}
		if (healthPct < 60) {
			return { tone: 'pause', shape: 'bars', label: 'Degraded' };
		}
		if (config.state === 'not_charging') {
			return { tone: 'stop', shape: 'square', label: 'Not charging' };
		}
		return { tone: 'run', shape: 'circle', label: BATTERY_STATE_LABELS[config.state] };
	});

	const chargeMeterKind = $derived<'used' | 'warn' | 'err'>(
		!config.present
			? 'used'
			: config.state === 'critical' || config.charge_percent <= config.low_percent
				? 'err'
				: config.charge_percent <= config.warning_percent
					? 'warn'
					: 'used'
	);

	const healthMeterKind = $derived<'used' | 'warn' | 'err'>(
		healthPct < 45 ? 'err' : healthPct < 70 ? 'warn' : 'used'
	);

	const activePreset = $derived(matchBatteryPreset(config, presets));

	const presetOptions = $derived([
		...presets.map((p) => ({ value: p.id, label: p.label })),
		...(activePreset === 'custom' ? [{ value: 'custom', label: 'Custom' }] : [])
	]);

	const draftProblem = $derived(validateBatteryDraft(draft, limits));

	function handleAcToggle(checked: boolean) {
		draft.ac_online = checked;
		if (!draft.present) {
			draft.state = 'not_charging';
			draft.rate_mw = 0;
			return;
		}
		if (!checked) {
			if (draft.state === 'full' || draft.state === 'charging' || draft.state === 'not_charging') {
				draft.state = draft.charge_percent <= draft.low_percent ? 'critical' : 'discharging';
			}
			if (draft.rate_mw === 0) draft.rate_mw = 15_000;
		} else if (draft.state === 'discharging') {
			draft.state = draft.charge_percent >= 99.5 ? 'full' : 'charging';
			if (draft.state === 'full') draft.rate_mw = 0;
		}
	}

	function handlePresentToggle(checked: boolean) {
		draft.present = checked;
		if (!checked) {
			draft.charge_percent = 0;
			draft.state = 'not_charging';
			draft.rate_mw = 0;
			draft.voltage_mv = 0;
		} else {
			if (draft.voltage_mv === 0) draft.voltage_mv = draft.design_voltage_mv || 11_400;
			if (draft.charge_percent === 0) draft.charge_percent = 80;
			draft.state = draft.ac_online
				? draft.charge_percent >= 99.5
					? 'full'
					: 'charging'
				: 'discharging';
		}
	}

	function handleHealthInput(nextPct: number) {
		healthDraft = nextPct;
		if (!Number.isFinite(nextPct) || !Number.isFinite(draft.design_capacity_mwh)) return;
		const maxFull = Math.min(
			limits.max_capacity_mwh,
			Math.floor((draft.design_capacity_mwh * limits.max_health_percent) / 100)
		);
		const computed = Math.round((draft.design_capacity_mwh * nextPct) / 100);
		draft.full_charge_capacity_mwh = Math.max(limits.min_capacity_mwh, Math.min(maxFull, computed));
	}

	function syncHealthFromCapacities() {
		healthDraft = computeBatteryHealthPercent(
			draft.full_charge_capacity_mwh,
			draft.design_capacity_mwh
		);
	}

	async function applySet(req: SetBatteryRequest) {
		const id = m.id;
		const machineName = m.name;
		const payload = $state.snapshot(req);
		const run = async () => {
			saving = true;
			const r = await attempt(
				() => api.setBattery(id, payload),
				`Couldn’t update virtual battery on ${machineName}`,
				() => void run()
			);
			saving = false;
			if (r) {
				editing = false;
				qc.setQueryData(keys.machineBattery(id), r);
				void qc.invalidateQueries({ queryKey: keys.machine(id) });
				void qc.invalidateQueries({ queryKey: keys.machines });
				toasts.success(
					r.config.enabled
						? `${machineName}: virtual battery updated`
						: `${machineName}: virtual battery disabled`
				);
			}
		};
		await run();
	}

	async function applyPatch(req: PatchBatteryRequest, successMsg: string) {
		const id = m.id;
		const machineName = m.name;
		const payload = $state.snapshot(req);
		const run = async () => {
			saving = true;
			const r = await attempt(
				() => api.patchBattery(id, payload),
				`Couldn’t update virtual battery on ${machineName}`,
				() => void run()
			);
			saving = false;
			if (r) {
				editing = false;
				qc.setQueryData(keys.machineBattery(id), r);
				void qc.invalidateQueries({ queryKey: keys.machine(id) });
				void qc.invalidateQueries({ queryKey: keys.machines });
				toasts.success(successMsg);
			}
		};
		await run();
	}

	async function applyPreset(presetId: string) {
		if (presetId === 'custom' || saving) return;
		const preset = presets.find((p) => p.id === presetId);
		const label = preset?.label ?? presetId;
		await applyPatch({ preset: presetId }, `${m.name}: battery profile “${label}” applied`);
	}

	function submitDraft() {
		if (draftProblem || saving) return;
		// Send explicit capacities rather than `health_percent` (they are mutually exclusive in the API).
		const patch: PatchBatteryRequest = {
			ac_online: draft.ac_online,
			present: draft.present,
			charge_percent: draft.charge_percent,
			state: draft.state,
			rate_mw: draft.rate_mw,
			design_capacity_mwh: draft.design_capacity_mwh,
			full_charge_capacity_mwh: draft.full_charge_capacity_mwh,
			cycle_count: draft.cycle_count,
			voltage_mv: draft.voltage_mv,
			warning_percent: draft.warning_percent,
			low_percent: draft.low_percent
		};
		void applyPatch(patch, `${m.name}: virtual battery updated`);
	}

	const linuxCmd =
		'grep . /sys/class/power_supply/BAT0/{status,capacity,energy_full,energy_full_design,cycle_count} /sys/class/power_supply/AC0/online';
	const winCmd =
		'Get-CimInstance Win32_Battery | Select-Object Name,BatteryStatus,EstimatedChargeRemaining; powercfg /batteryreport';
</script>

<section
	class="card pad stack reveal-rise"
	style="--i:{revealIndex};gap:12px"
	aria-labelledby="battery-t"
>
	<div class="between" style="align-items:center;gap:12px">
		<h2 id="battery-t" class="sec-title">Virtual battery</h2>
		<StatusBadge look={summaryLook} />
	</div>

	{#if isMac}
		<p class="xs muted">Virtual battery emulation isn’t supported on macOS machines.</p>
	{:else if !config.enabled}
		<p class="sm muted">
			Off. Enable virtual battery hardware to test charge levels, AC plug events, and battery wear
			inside Linux and Windows guests.
		</p>
		{#if canUse}
			<div class="row" style="gap:8px;flex-wrap:wrap">
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={saving || isRunning}
					onclick={() => void applySet({ enabled: true, preset: 'healthy_ac' })}
				>
					{saving ? 'Enabling…' : 'Enable virtual battery'}
				</button>
			</div>
			{#if isRunning}
				<span class="help">
					Stop the machine once to attach virtual battery hardware. Once attached, charge, AC power,
					and health change live while it runs.
				</span>
			{/if}
		{/if}
	{:else}
		{#if !hardwareAttached}
			<div class="note" role="status">
				<Icon name="info" size={16} />
				<span>
					Configured. Virtual battery hardware attaches the next time this machine starts.
				</span>
			</div>
		{/if}

		{#if canUse && presetOptions.length > 0 && !editing}
			<div class="stack" style="gap:6px">
				<span class="xs muted">Quick profile</span>
				<Segmented
					value={activePreset}
					options={presetOptions}
					label="Virtual battery preset"
					wrap={true}
					onchange={(next: string) => void applyPreset(next)}
				/>
			</div>
		{/if}

		{#if !editing}
			<div class="bat-meters">
				<div class="bat-meter-card stack g-6">
					<div class="between-sm">
						<span class="xs muted">Charge</span>
						<span class="sm semi num mono">
							{config.present ? formatPct(config.charge_percent) : 'Removed'}
						</span>
					</div>
					<Meter
						size="thin"
						label="Battery charge"
						total={100}
						valueText={config.present
							? `${formatPct(config.charge_percent)} (${formatInt(remainingMwh)} mWh remaining)`
							: 'Battery pack removed'}
						segments={[
							{
								value: config.present ? config.charge_percent : 0,
								kind: chargeMeterKind
							}
						]}
					/>
					<span class="xs muted num mono">
						{config.present
							? `${formatInt(remainingMwh)} / ${formatInt(config.full_charge_capacity_mwh)} mWh`
							: 'No battery pack inserted'}
					</span>
				</div>

				<div class="bat-meter-card stack g-6">
					<div class="between-sm">
						<span class="xs muted">Battery health</span>
						<span class="sm semi num mono">{formatPct(healthPct)}</span>
					</div>
					<Meter
						size="thin"
						label="Battery health"
						total={100}
						valueText={`${formatPct(healthPct)} (${formatInt(config.full_charge_capacity_mwh)} of ${formatInt(config.design_capacity_mwh)} mWh design capacity)`}
						segments={[
							{
								value: Math.min(100, healthPct),
								kind: healthMeterKind
							}
						]}
					/>
					<span class="xs muted num mono">
						{formatInt(config.full_charge_capacity_mwh)} / {formatInt(config.design_capacity_mwh)} mWh
					</span>
				</div>
			</div>

			<dl class="bat-stats">
				<div class="bat-stat">
					<dt class="xs muted">AC adapter</dt>
					<dd class="sm">{config.ac_online ? 'Plugged in' : 'Unplugged'}</dd>
				</div>
				<div class="bat-stat">
					<dt class="xs muted">State</dt>
					<dd class="sm">
						{config.present ? BATTERY_STATE_LABELS[config.state] : 'No battery'}
					</dd>
				</div>
				<div class="bat-stat">
					<dt class="xs muted">Cycles</dt>
					<dd class="sm num mono">{config.present ? formatInt(config.cycle_count) : '—'}</dd>
				</div>
				<div class="bat-stat">
					<dt class="xs muted">Voltage</dt>
					<dd class="sm num mono">{formatVoltageMv(config.voltage_mv, config.present)}</dd>
				</div>
				<div class="bat-stat">
					<dt class="xs muted">Power rate</dt>
					<dd class="sm num mono">{formatPowerMw(config.rate_mw)}</dd>
				</div>
				<div class="bat-stat">
					<dt class="xs muted">Warn / low</dt>
					<dd class="sm num mono">{config.warning_percent}% / {config.low_percent}%</dd>
				</div>
			</dl>

			{#if canUse}
				<div class="row" style="gap:8px;flex-wrap:wrap">
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={saving}
						onclick={() => (editing = true)}
					>
						Adjust battery…
					</button>
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={saving || isRunning}
						title={isRunning ? 'Stop the machine to detach virtual battery hardware' : undefined}
						onclick={() => void applySet({ enabled: false })}
					>
						Disable
					</button>
				</div>
			{/if}
		{:else}
			<form
				class="stack tray-in g-12"
				novalidate
				onsubmit={(e) => {
					e.preventDefault();
					submitDraft();
				}}
			>
				<div class="bat-edit-box stack g-12">
					<div class="row g-16">
						<label class="row sm bat-check">
							<input
								type="checkbox"
								checked={draft.ac_online}
								onchange={(e) => handleAcToggle(e.currentTarget.checked)}
							/>
							<span>AC adapter plugged in</span>
						</label>
						<label class="row sm bat-check">
							<input
								type="checkbox"
								checked={draft.present}
								onchange={(e) => handlePresentToggle(e.currentTarget.checked)}
							/>
							<span>Battery pack inserted</span>
						</label>
					</div>

					<div class="bat-slider-row">
						<label class="xs muted" for="bat-charge-range-{m.id}">Charge</label>
						<input
							id="bat-charge-range-{m.id}"
							type="range"
							min={limits.min_charge_percent}
							max={limits.max_charge_percent}
							step="1"
							disabled={!draft.present}
							class="bat-range"
							bind:value={draft.charge_percent}
						/>
						<div class="row g-6 bat-num-unit">
							<label class="sr-only" for="bat-charge-{m.id}">Charge percentage</label>
							<input
								id="bat-charge-{m.id}"
								type="number"
								class="input sm mono num bat-num-sm"
								min={limits.min_charge_percent}
								max={limits.max_charge_percent}
								step="0.5"
								disabled={!draft.present}
								bind:value={draft.charge_percent}
							/>
							<span class="xs muted">%</span>
						</div>
					</div>

					<div class="bat-slider-row">
						<label class="xs muted" for="bat-health-range-{m.id}">Health</label>
						<input
							id="bat-health-range-{m.id}"
							type="range"
							min="10"
							max="100"
							step="1"
							class="bat-range"
							value={Number.isFinite(healthDraft)
								? Math.min(100, Math.max(10, Math.round(healthDraft)))
								: 100}
							oninput={(e) => handleHealthInput(e.currentTarget.valueAsNumber)}
						/>
						<div class="row g-6 bat-num-unit">
							<label class="sr-only" for="bat-health-{m.id}">Battery health percentage</label>
							<input
								id="bat-health-{m.id}"
								type="number"
								class="input sm mono num bat-num-sm"
								min={limits.min_health_percent}
								max={limits.max_health_percent}
								step="0.5"
								value={Number.isFinite(healthDraft) ? healthDraft : ''}
								oninput={(e) => handleHealthInput(e.currentTarget.valueAsNumber)}
							/>
							<span class="xs muted">%</span>
						</div>
					</div>

					<div class="bat-edit-grid">
						<div class="field">
							<label class="xs muted" for="bat-state-{m.id}">Charging state</label>
							<select
								id="bat-state-{m.id}"
								class="input sm"
								disabled={!draft.present}
								bind:value={draft.state}
							>
								{#each BATTERY_STATES as st (st.value)}
									<option value={st.value}>{st.label}</option>
								{/each}
							</select>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-rate-{m.id}">Power rate (mW)</label>
							<input
								id="bat-rate-{m.id}"
								type="number"
								class="input sm mono num"
								min="0"
								max={limits.max_rate_mw}
								step="500"
								disabled={!draft.present}
								bind:value={draft.rate_mw}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-full-{m.id}">Full capacity (mWh)</label>
							<input
								id="bat-full-{m.id}"
								type="number"
								class="input sm mono num"
								min={limits.min_capacity_mwh}
								max={limits.max_capacity_mwh}
								step="500"
								bind:value={draft.full_charge_capacity_mwh}
								oninput={syncHealthFromCapacities}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-design-{m.id}">Design capacity (mWh)</label>
							<input
								id="bat-design-{m.id}"
								type="number"
								class="input sm mono num"
								min={limits.min_capacity_mwh}
								max={limits.max_capacity_mwh}
								step="500"
								bind:value={draft.design_capacity_mwh}
								oninput={syncHealthFromCapacities}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-cycles-{m.id}">Cycle count</label>
							<input
								id="bat-cycles-{m.id}"
								type="number"
								class="input sm mono num"
								min="0"
								max={limits.max_cycle_count}
								step="1"
								bind:value={draft.cycle_count}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-voltage-{m.id}">Voltage (mV)</label>
							<input
								id="bat-voltage-{m.id}"
								type="number"
								class="input sm mono num"
								min={draft.present ? limits.min_voltage_mv : 0}
								max={limits.max_voltage_mv}
								step="50"
								bind:value={draft.voltage_mv}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-warn-{m.id}">Warning threshold (%)</label>
							<input
								id="bat-warn-{m.id}"
								type="number"
								class="input sm mono num"
								min="0"
								max="100"
								step="1"
								bind:value={draft.warning_percent}
							/>
						</div>

						<div class="field">
							<label class="xs muted" for="bat-low-{m.id}">Low threshold (%)</label>
							<input
								id="bat-low-{m.id}"
								type="number"
								class="input sm mono num"
								min="0"
								max="100"
								step="1"
								bind:value={draft.low_percent}
							/>
						</div>
					</div>
				</div>

				{#if draftProblem}
					<div class="note bad" role="alert">
						<Icon name="warning" /><span>{draftProblem}</span>
					</div>
				{/if}

				<div class="row g-8">
					<button type="submit" class="btn btn-sec btn-sm" disabled={saving || !!draftProblem}>
						{saving ? 'Applying…' : 'Apply'}
					</button>
					<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
						Cancel
					</button>
				</div>
				<span class="help">
					Changes apply live without restarting. Guests receive power and battery health updates
					within about a second.
				</span>
			</form>
		{/if}

		<div>
			<button
				type="button"
				class="disclosure-btn"
				aria-expanded={guestHelpOpen}
				aria-controls="bat-help-{m.id}"
				onclick={() => (guestHelpOpen = !guestHelpOpen)}
			>
				<Icon name="chevronDown" size={14} />
				<span>How to read battery inside the guest</span>
			</button>
			{#if guestHelpOpen}
				<div id="bat-help-{m.id}" class="stack tray-in" style="gap:8px;margin-top:8px">
					<div class="stack" style="gap:4px">
						<span class="xs muted">Linux (ACPI power_supply, UPower)</span>
						<div class="between" style="gap:8px;align-items:center">
							<code class="xs mono wrap-any min-0">{linuxCmd}</code>
							<CopyButton text={linuxCmd} label="Copy Linux command" toastLabel="Linux command" />
						</div>
					</div>
					<div class="stack" style="gap:4px">
						<span class="xs muted">Windows (WMI, taskbar battery, powercfg /batteryreport)</span>
						<div class="between" style="gap:8px;align-items:center">
							<code class="xs mono wrap-any min-0">{winCmd}</code>
							<CopyButton text={winCmd} label="Copy Windows command" toastLabel="Windows command" />
						</div>
					</div>
				</div>
			{/if}
		</div>
	{/if}
</section>

<style>
	.bat-meters {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 10px;
	}
	.bat-meter-card {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
		min-width: 0;
	}
	.bat-stats {
		margin: 0;
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(140px, 100%), 1fr));
		gap: 10px 16px;
		padding: 10px 0 4px;
		border-top: 1px solid var(--border);
	}
	.bat-stat {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
	}
	.bat-stat dd {
		margin: 0;
		overflow-wrap: anywhere;
	}
	.bat-edit-box {
		padding: 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.bat-check {
		cursor: pointer;
	}
	.bat-check input {
		accent-color: var(--primary);
		width: 16px;
		height: 16px;
		flex: none;
	}
	.bat-slider-row {
		display: grid;
		grid-template-columns: 56px minmax(80px, 1fr) auto;
		gap: 8px 10px;
		align-items: center;
	}
	.bat-range {
		width: 100%;
		min-width: 0;
		accent-color: var(--primary);
	}
	.bat-num-unit {
		flex-wrap: nowrap;
	}
	.bat-num-sm {
		width: 78px;
	}
	.bat-edit-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(155px, 100%), 1fr));
		gap: 10px 12px;
	}
	@media (max-width: 420px) {
		.bat-slider-row {
			grid-template-columns: minmax(0, 1fr) auto;
		}
		.bat-slider-row > label {
			grid-column: 1 / -1;
		}
	}
</style>
