<script lang="ts">
	// Machine page: virtual IPMI 2.0 thermal sensors for Linux and Windows KVM guests.
	// Hardware attaches/detaches while stopped; once attached, temperatures, thresholds,
	// and fault states apply live without restarting the guest.
	import { useQueryClient } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { ThermalConfig } from '#lib/api/types/ThermalConfig.js';
	import type { ThermalSensor } from '#lib/api/types/ThermalSensor.js';
	import { attempt } from '#lib/data/actions.js';
	import { machineThermalQuery, thermalPresetsQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import type { StatusLook } from '#lib/domain/status.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		m,
		canUse,
		revealIndex = 4
	}: { m: Machine; canUse: boolean; revealIndex?: number } = $props();

	const qc = useQueryClient();
	const isMac = $derived(m.os === 'mac_os' || m.provider === 'tart');
	const presetsQ = thermalPresetsQuery();
	const thermalQ = machineThermalQuery(
		() => m.id,
		() => !m.imported && m.state !== 'archived' && !isMac
	);

	const presets = $derived(presetsQ.data?.presets ?? []);
	const config = $derived<ThermalConfig>(
		thermalQ.data?.config ?? m.thermal ?? { enabled: false, sensors: [] }
	);
	const hardwareAttached = $derived(
		thermalQ.data?.hardware_attached ?? m.hardware?.thermal_sensors ?? config.enabled
	);
	const isRunning = $derived(m.state === 'running');

	let editing = $state(false);
	let saving = $state(false);
	let guestHelpOpen = $state(false);
	let draftSensors = $state<ThermalSensor[]>([]);

	function sensorLook(s: ThermalSensor): StatusLook {
		if (s.fault) return { tone: 'err', shape: 'triangle', label: 'Fault' };
		if (s.critical_c !== undefined && s.temperature_c >= s.critical_c) {
			return { tone: 'err', shape: 'triangle', label: 'Critical' };
		}
		if (s.warning_c !== undefined && s.temperature_c >= s.warning_c) {
			return { tone: 'pause', shape: 'bars', label: 'Warning' };
		}
		return { tone: 'run', shape: 'circle', label: 'OK' };
	}

	const summaryLook = $derived.by((): StatusLook => {
		if (!config.enabled) return { tone: 'stop', shape: 'square', label: 'Off' };
		if (!hardwareAttached) return { tone: 'pause', shape: 'bars', label: 'Pending start' };
		if (
			config.sensors.some(
				(s) => s.fault || (s.critical_c !== undefined && s.temperature_c >= s.critical_c)
			)
		) {
			return { tone: 'err', shape: 'triangle', label: 'Critical' };
		}
		if (config.sensors.some((s) => s.warning_c !== undefined && s.temperature_c >= s.warning_c)) {
			return { tone: 'pause', shape: 'bars', label: 'Warning' };
		}
		return { tone: 'run', shape: 'circle', label: 'Active' };
	});

	const activePreset = $derived.by((): string => {
		if (!config.enabled) return 'custom';
		for (const p of presets) {
			if (
				p.sensors.length === config.sensors.length &&
				p.sensors.every(
					(ps, i) =>
						config.sensors[i]?.id === ps.id &&
						!config.sensors[i]?.fault &&
						Math.abs((config.sensors[i]?.temperature_c ?? 0) - ps.temperature_c) < 0.05
				)
			) {
				return p.id;
			}
		}
		return 'custom';
	});

	const presetOptions = $derived([
		...presets.map((p) => ({ value: p.id, label: p.label })),
		...(activePreset === 'custom' ? [{ value: 'custom', label: 'Custom' }] : [])
	]);

	function startEditing() {
		draftSensors = config.sensors.map((s) => ({ ...s }));
		editing = true;
	}

	function addSensor() {
		if (draftSensors.length >= 16) return;
		let n = draftSensors.length + 1;
		while (draftSensors.some((s) => s.id === `sensor_${n}`)) n += 1;
		draftSensors = [
			...draftSensors,
			{
				id: `sensor_${n}`,
				name: `Sensor ${n}`,
				temperature_c: 35,
				warning_c: 75,
				critical_c: 90,
				fault: false
			}
		];
	}

	function removeSensor(idx: number) {
		if (draftSensors.length <= 1) return;
		draftSensors = draftSensors.filter((_, i) => i !== idx);
	}

	const draftProblem = $derived.by((): string => {
		if (draftSensors.length === 0) return 'Keep at least one sensor while enabled.';
		const seen: Record<string, true> = {};
		for (const s of draftSensors) {
			const id = s.id.trim().toLowerCase();
			if (!id || !/^[a-z0-9][a-z0-9_-]{0,31}$/.test(id)) {
				return `Invalid sensor id “${s.id}” (use lowercase letters, digits, _ or -).`;
			}
			if (seen[id]) return `Duplicate sensor id “${id}”.`;
			seen[id] = true;
			const name = s.name.trim();
			if (!name || name.length > 16 || !/^[\x20-\x7e]+$/.test(name)) {
				return `Sensor “${id}”: name must be 1–16 printable ASCII characters.`;
			}
			if (!Number.isFinite(s.temperature_c) || s.temperature_c < -128 || s.temperature_c > 127) {
				return `Sensor “${id}”: temperature must be between -128°C and 127°C.`;
			}
			if (
				s.warning_c !== undefined &&
				(!Number.isFinite(s.warning_c) || s.warning_c < -128 || s.warning_c > 127)
			) {
				return `Sensor “${id}”: warning threshold must be between -128°C and 127°C.`;
			}
			if (
				s.critical_c !== undefined &&
				(!Number.isFinite(s.critical_c) || s.critical_c < -128 || s.critical_c > 127)
			) {
				return `Sensor “${id}”: critical threshold must be between -128°C and 127°C.`;
			}
			if (s.warning_c !== undefined && s.critical_c !== undefined && s.warning_c >= s.critical_c) {
				return `Sensor “${id}”: warning (${s.warning_c}°C) must be below critical (${s.critical_c}°C).`;
			}
		}
		return '';
	});

	async function applySet(req: { enabled?: boolean; preset?: string; sensors?: ThermalSensor[] }) {
		const id = m.id;
		const machineName = m.name;
		const payload = $state.snapshot(req);
		saving = true;
		const r = await attempt(
			() => api.setThermal(id, payload),
			`Couldn’t update thermal sensors on ${machineName}`,
			() => void applySet(payload)
		);
		saving = false;
		if (r) {
			editing = false;
			qc.setQueryData(keys.machineThermal(id), r);
			void qc.invalidateQueries({ queryKey: keys.machine(id) });
			void qc.invalidateQueries({ queryKey: keys.machines });
			toasts.success(
				r.config.enabled
					? `${machineName}: thermal sensors updated`
					: `${machineName}: thermal sensors disabled`
			);
		}
	}

	async function applyPreset(presetId: string) {
		if (presetId === 'custom' || saving) return;
		const id = m.id;
		const machineName = m.name;
		saving = true;
		const r = await attempt(
			() => api.patchThermal(id, { preset: presetId, sensors: [] }),
			`Couldn’t apply thermal preset on ${machineName}`,
			() => void applyPreset(presetId)
		);
		saving = false;
		if (r) {
			qc.setQueryData(keys.machineThermal(id), r);
			void qc.invalidateQueries({ queryKey: keys.machine(id) });
			toasts.success(`${machineName}: thermal preset “${presetId}” applied`);
		}
	}

	const linuxCmd = 'grep . /sys/class/thermal/thermal_zone*/temp';
	const winCmd =
		"(Get-Counter '\\Thermal Zone Information(*)\\Temperature').CounterSamples | Select-Object Path,CookedValue";
</script>

<section
	class="card pad stack reveal-rise"
	style="--i:{revealIndex};gap:12px"
	aria-labelledby="thermal-t"
>
	<div class="between" style="align-items:center;gap:12px">
		<h2 id="thermal-t" class="sec-title">Thermal sensors</h2>
		<StatusBadge look={summaryLook} />
	</div>

	{#if isMac}
		<p class="xs muted">Virtual thermal sensors aren’t supported on macOS machines.</p>
	{:else if !config.enabled}
		<p class="sm muted">
			Off. Enable virtual thermal sensors to expose live temperatures, thresholds, and faults to
			Linux and Windows guests.
		</p>
		{#if canUse}
			<div class="row" style="gap:8px;flex-wrap:wrap">
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={saving || isRunning}
					onclick={() => void applySet({ enabled: true, preset: 'normal' })}
				>
					{saving ? 'Enabling…' : 'Enable thermal sensors'}
				</button>
			</div>
			{#if isRunning}
				<span class="help">
					Stop the machine once to attach virtual thermal hardware. Once attached, readings change
					live while it runs.
				</span>
			{/if}
		{/if}
	{:else}
		{#if canUse && presetOptions.length > 0 && !editing}
			<div class="stack" style="gap:6px">
				<span class="xs muted">Quick profile</span>
				<Segmented
					value={activePreset}
					options={presetOptions}
					label="Thermal sensor preset"
					wrap={true}
					onchange={(next: string) => void applyPreset(next)}
				/>
			</div>
		{/if}

		{#if !editing}
			<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
			<div class="scroll" tabindex="0" role="region" aria-label="Virtual thermal sensors">
				<table class="thermal-tbl">
					<thead>
						<tr>
							<th scope="col">Sensor</th>
							<th scope="col" class="ta-r">Temp</th>
							<th scope="col" class="ta-r">Warn / Crit</th>
							<th scope="col">State</th>
						</tr>
					</thead>
					<tbody>
						{#each config.sensors as s (s.id)}
							<tr>
								<td class="min-0">
									<div class="wrap-any" style="font-weight:500">{s.name}</div>
									<div class="xs mono muted">{s.id}</div>
								</td>
								<td class="ta-r num mono">
									{s.fault ? '—' : `${s.temperature_c.toFixed(1)}°C`}
								</td>
								<td class="ta-r num mono xs muted">
									{s.warning_c !== undefined ? `${s.warning_c.toFixed(0)}°` : '—'} / {s.critical_c !==
									undefined
										? `${s.critical_c.toFixed(0)}°`
										: '—'}
								</td>
								<td><StatusBadge look={sensorLook(s)} dense /></td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>

			{#if canUse}
				<div class="row" style="gap:8px;flex-wrap:wrap">
					<button type="button" class="btn btn-sec btn-sm" disabled={saving} onclick={startEditing}>
						Edit sensors…
					</button>
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={saving || isRunning}
						title={isRunning ? 'Stop the machine to detach virtual thermal hardware' : undefined}
						onclick={() => void applySet({ enabled: false })}
					>
						Disable
					</button>
				</div>
			{/if}
		{:else}
			<form
				class="stack tray-in"
				style="gap:12px"
				novalidate
				onsubmit={(e) => {
					e.preventDefault();
					if (!draftProblem) void applySet({ enabled: true, sensors: draftSensors });
				}}
			>
				<div class="stack" style="gap:10px">
					{#each draftSensors as s, idx (idx)}
						<div class="sensor-edit-row stack" style="gap:8px">
							<div class="between" style="gap:8px;align-items:center">
								<div class="row" style="gap:8px;flex:1;min-width:0;flex-wrap:wrap">
									<label class="sr-only" for="th-name-{m.id}-{idx}">Sensor name</label>
									<input
										id="th-name-{m.id}-{idx}"
										type="text"
										class="input"
										maxlength="16"
										style="flex:1 1 130px;min-width:0"
										placeholder="Sensor name"
										bind:value={s.name}
									/>
									<label class="sr-only" for="th-id-{m.id}-{idx}">Sensor id</label>
									<input
										id="th-id-{m.id}-{idx}"
										type="text"
										class="input mono xs"
										maxlength="32"
										style="flex:0 1 110px;min-width:0"
										placeholder="id"
										bind:value={s.id}
									/>
								</div>
								{#if draftSensors.length > 1}
									<button
										type="button"
										class="btn btn-gh btn-sm"
										aria-label="Remove {s.name || s.id}"
										onclick={() => removeSensor(idx)}
									>
										Remove
									</button>
								{/if}
							</div>

							<div class="sensor-sliders">
								<div class="row" style="gap:8px;align-items:center;min-width:0">
									<label class="xs muted" for="th-range-{m.id}-{idx}">Temp</label>
									<input
										id="th-range-{m.id}-{idx}"
										type="range"
										min="-40"
										max="120"
										step="1"
										disabled={s.fault}
										style="flex:1;min-width:80px"
										bind:value={s.temperature_c}
									/>
									<label class="sr-only" for="th-temp-{m.id}-{idx}">Temperature °C</label>
									<input
										id="th-temp-{m.id}-{idx}"
										type="number"
										class="input mono num"
										min="-128"
										max="127"
										step="0.5"
										disabled={s.fault}
										style="width:82px"
										bind:value={s.temperature_c}
									/>
									<span class="xs muted">°C</span>
								</div>

								<div class="row" style="gap:8px;flex-wrap:wrap;align-items:center">
									<label class="xs muted" for="th-warn-{m.id}-{idx}">Warn</label>
									<input
										id="th-warn-{m.id}-{idx}"
										type="number"
										class="input mono num xs"
										min="-128"
										max="127"
										step="1"
										placeholder="—"
										style="width:70px"
										value={s.warning_c ?? ''}
										oninput={(e) => {
											const v = e.currentTarget.value.trim();
											s.warning_c = v === '' ? undefined : Number(v);
										}}
									/>
									<label class="xs muted" for="th-crit-{m.id}-{idx}">Crit</label>
									<input
										id="th-crit-{m.id}-{idx}"
										type="number"
										class="input mono num xs"
										min="-128"
										max="127"
										step="1"
										placeholder="—"
										style="width:70px"
										value={s.critical_c ?? ''}
										oninput={(e) => {
											const v = e.currentTarget.value.trim();
											s.critical_c = v === '' ? undefined : Number(v);
										}}
									/>
									<label class="row xs" style="gap:6px;cursor:pointer">
										<input type="checkbox" bind:checked={s.fault} />
										<span>Fault</span>
									</label>
								</div>
							</div>
						</div>
					{/each}
				</div>

				{#if draftProblem}
					<div class="note bad" role="alert">
						<Icon name="warning" /><span>{draftProblem}</span>
					</div>
				{/if}

				<div class="between" style="gap:8px;flex-wrap:wrap">
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={draftSensors.length >= 16}
						onclick={addSensor}
					>
						Add sensor
					</button>
					<div class="row" style="gap:8px">
						<button type="submit" class="btn btn-sec btn-sm" disabled={saving || !!draftProblem}>
							{saving ? 'Applying…' : 'Apply'}
						</button>
						<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
							Cancel
						</button>
					</div>
				</div>
				<span class="help">
					Changes apply live without restarting. Guests see new values on the next sensor poll.
				</span>
			</form>
		{/if}

		<div>
			<button
				type="button"
				class="disclosure-btn"
				aria-expanded={guestHelpOpen}
				aria-controls="th-help-{m.id}"
				onclick={() => (guestHelpOpen = !guestHelpOpen)}
			>
				<Icon name="chevronDown" size={14} class={guestHelpOpen ? 'rot-180' : ''} />
				<span>How to read sensors inside the guest</span>
			</button>
			{#if guestHelpOpen}
				<div id="th-help-{m.id}" class="stack tray-in" style="gap:8px;margin-top:8px">
					<div class="stack" style="gap:4px">
						<span class="xs muted">Linux (ACPI thermal zones, hwmon, ipmitool)</span>
						<div class="between" style="gap:8px;align-items:center">
							<code class="xs mono wrap-any min-0">{linuxCmd}</code>
							<CopyButton text={linuxCmd} label="Copy Linux command" toastLabel="Linux command" />
						</div>
					</div>
					<div class="stack" style="gap:4px">
						<span class="xs muted">Windows (Performance Counters, ACPI WMI, IPMI)</span>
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
	.thermal-tbl {
		width: 100%;
		border-collapse: collapse;
		font-size: 13px;
	}
	.thermal-tbl th,
	.thermal-tbl td {
		text-align: left;
		padding: 8px 8px;
		border-bottom: 1px solid var(--border);
		vertical-align: middle;
	}
	.thermal-tbl th:first-child,
	.thermal-tbl td:first-child {
		padding-left: 0;
	}
	.thermal-tbl th:last-child,
	.thermal-tbl td:last-child {
		padding-right: 0;
	}
	@media (max-width: 440px) {
		.thermal-tbl th:nth-child(3),
		.thermal-tbl td:nth-child(3) {
			display: none;
		}
	}
	.thermal-tbl th {
		font-size: 11.5px;
		font-weight: 600;
		color: var(--muted-foreground);
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}
	.thermal-tbl th.ta-r,
	.thermal-tbl td.ta-r {
		text-align: right;
	}
	.thermal-tbl tbody tr:last-child td {
		border-bottom: 0;
	}
	.sensor-edit-row {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.sensor-sliders {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 8px;
		align-items: center;
	}
	:global(.rot-180) {
		transform: rotate(180deg);
	}
</style>
