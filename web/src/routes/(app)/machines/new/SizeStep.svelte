<script lang="ts">
	// Step 2 of the new-machine wizard: pick a size preset and optional hardware, network,
	// and automatic expiry settings.
	import { RadioGroup } from 'bits-ui';
	import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
	import type { SizePreset } from '#lib/api/types/SizePreset.js';
	import type { WifiOptions } from '#lib/api/types/WifiOptions.js';
	import type { Cost } from '#lib/domain/capacity.js';
	import {
		BATTERY_PRESET_SHORT_LABELS,
		WIZARD_BATTERY_OPTIONS,
		type WizardBatteryPreset
	} from '#lib/domain/battery.js';
	import { CUSTOM_LIMITS, PRESETS, presetBlurb, type OsChoice } from '#lib/domain/catalog.js';
	import { EXPIRY_LIMITS } from '#lib/domain/lifecycle.js';
	import type { NetChoice } from '#lib/domain/network.js';
	import type { NodeCompatibility } from '#lib/domain/nodes.js';
	import NetPicker from '#lib/machines/NetPicker.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import SizeCard from '#lib/ui/SizeCard.svelte';

	type ExpiryOption = 'never' | '1' | '7' | '30' | 'custom';
	type PresetInfo = (typeof PRESETS)[number];

	let {
		preset = $bindable(),
		custom = $bindable(),
		advOpen = $bindable(),
		netChoice = $bindable(),
		netGroup = $bindable(),
		netShaping = $bindable(),
		thermalPreset = $bindable<'off' | 'normal' | 'warm' | 'throttling' | 'overheat' | 'cold'>(
			'off'
		),
		batteryPreset = $bindable<WizardBatteryPreset>('off'),
		wifi = $bindable(false),
		expiry = $bindable(),
		expiryCustom = $bindable(),
		nodeId = $bindable(''),
		nodeOptions = [],
		previewNode = undefined,
		nodeLabels = [],
		inheritedNodeLabels = [],
		availableNodeLabels = [],
		ontoggleNodeLabel = () => {},
		onaddNodeLabels = () => {},
		os,
		presetCosts,
		cost,
		capacity,
		capacityError,
		onretryCapacity,
		netOptions,
		wifiOptions = undefined,
		wifiProblem = '',
		netText,
		customProblem,
		minimum,
		expiryDays,
		expiryProblem,
		keptText
	}: {
		preset: SizePreset;
		custom: { vcpus: number; memoryGb: number; diskGb: number };
		advOpen: boolean;
		netChoice: NetChoice;
		netGroup: string;
		netShaping: NetShaping;
		thermalPreset?: 'off' | 'normal' | 'warm' | 'throttling' | 'overheat' | 'cold';
		batteryPreset?: WizardBatteryPreset;
		wifi?: boolean;
		expiry: ExpiryOption;
		expiryCustom: number;
		nodeId?: string;
		nodeOptions?: NodeCompatibility[];
		previewNode?: NodeInfo;
		nodeLabels?: string[];
		inheritedNodeLabels?: string[];
		availableNodeLabels?: string[];
		ontoggleNodeLabel?: (label: string) => void;
		onaddNodeLabels?: (raw: string) => void;
		os: OsChoice;
		presetCosts: { p: PresetInfo; cost: Cost }[];
		cost: Cost;
		capacity: HostCapacity | undefined;
		capacityError: unknown;
		onretryCapacity: () => void;
		netOptions: NetworkOptions | undefined;
		wifiOptions?: WifiOptions | undefined;
		wifiProblem?: string;
		netText: string;
		customProblem: string;
		minimum: string | null;
		expiryDays: number | null;
		expiryProblem: string;
		keptText: string;
	} = $props();

	let customLabelInput = $state('');

	const isMac = $derived(os.os === 'mac_os');
	const targetNode = $derived(previewNode);
	const allChipLabels = $derived.by(() => {
		const out = [...availableNodeLabels];
		for (const lbl of nodeLabels) {
			if (!out.includes(lbl)) out.push(lbl);
		}
		for (const lbl of inheritedNodeLabels) {
			if (!out.includes(lbl)) out.push(lbl);
		}
		return out;
	});
	const providerLabel = (provider: ProviderKind) => (provider === 'tart' ? 'macOS' : 'Linux KVM');

	function submitCustomLabel() {
		const raw = customLabelInput.trim();
		if (!raw) return;
		onaddNodeLabels(raw);
		customLabelInput = '';
	}
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Choose a size</h2>
	<p class="sm muted step-sub">
		{targetNode
			? isMac
				? `RAM and VM slots come from ${targetNode.name}.`
				: `RAM and disk headroom come from ${targetNode.name}${nodeId ? '' : ' (best fit)'}.`
			: isMac
				? 'RAM and VM slots come from an eligible Mac node.'
				: 'RAM comes from an eligible compute node.'} Each bar shows what the size would take. <LearnMore
			page="sizes"
			about="sizes and quotas"
		/>
	</p>
</div>

{#if capacityError}
	<ErrorNote
		error={capacityError}
		context="Couldn’t check compute node capacity"
		onretry={onretryCapacity}
	/>
{/if}

<div class="size-wrap">
	<RadioGroup.Root
		bind:value={() => preset, (v) => (preset = v)}
		aria-label="Machine size"
		class="size-grid"
	>
		{#each presetCosts as { p, cost: c } (p.id)}
			<SizeCard
				value={p.id}
				name={p.name}
				blurb={presetBlurb(p.id, os)}
				cost={c}
				recommended={p.recommended}
			/>
		{/each}
		{#if preset === 'custom'}
			<SizeCard value="custom" name="Custom" blurb="Set under Advanced options." {cost} />
		{/if}
	</RadioGroup.Root>
</div>

<div class="row legend">
	<span>
		<span class="key m-used"></span>Already in use on {targetNode
			? targetNode.name
			: isMac
				? 'the Mac node'
				: 'the node'}
	</span>
	<span><span class="key m-add stripes"></span>This machine would add</span>
	<span><span class="key free"></span>Free</span>
</div>

{#if nodeOptions.length > 0}
	<div class="placement-grid">
		<div class="field">
			<label class="label" for="target-node">
				Target compute node <span class="opt">(optional)</span>
			</label>
			<select id="target-node" class="input" bind:value={nodeId}>
				<option value="">
					Automatic placement{targetNode && !nodeId ? ` (best fit: ${targetNode.name})` : ''}
				</option>
				{#each nodeOptions as opt (opt.node.id)}
					<option value={opt.node.id} disabled={!opt.compatible}>
						{opt.node.name} ({providerLabel(opt.node.provider)}, {opt.node.arch}){opt.compatible
							? ''
							: ` — ${opt.reason}`}
					</option>
				{/each}
			</select>
			<span class="help">
				Leave on automatic to schedule onto an eligible node with cached images and room.
			</span>
		</div>

		<div class="field">
			<label class="label" for="custom-node-label">
				Required node labels <span class="opt">(optional)</span>
			</label>
			{#if allChipLabels.length > 0}
				<div class="row g-6 label-chips" role="group" aria-label="Node placement labels">
					{#each allChipLabels as lbl (lbl)}
						{@const inherited = inheritedNodeLabels.includes(lbl)}
						{@const active = inherited || nodeLabels.includes(lbl)}
						<button
							type="button"
							class="label-chip"
							class:active
							disabled={inherited}
							aria-pressed={active}
							title={inherited ? 'Required by selected image or software pack' : undefined}
							onclick={() => ontoggleNodeLabel(lbl)}
						>
							<span class="mono">{lbl}</span>
							{#if inherited}<span class="xs muted">req</span>{/if}
						</button>
					{/each}
				</div>
			{/if}
			<div class="row g-8">
				<input
					id="custom-node-label"
					class="input mono grow"
					bind:value={customLabelInput}
					placeholder="gpu, nvme, lab-eu"
					spellcheck="false"
					onkeydown={(e: KeyboardEvent) => {
						if (e.key === 'Enter') {
							e.preventDefault();
							submitCustomLabel();
						}
					}}
				/>
				<button
					type="button"
					class="btn btn-sec"
					disabled={!customLabelInput.trim()}
					onclick={submitCustomLabel}
				>
					Add
				</button>
			</div>
			<span class="help"> Constrain scheduling to nodes carrying every selected label. </span>
		</div>
	</div>
{/if}

<div class="stack divider-top g-16">
	<button
		type="button"
		class="btn btn-gh adv-toggle"
		aria-expanded={advOpen}
		aria-controls="adv"
		onclick={() => (advOpen = !advOpen)}
	>
		<Icon name={advOpen ? 'chevronLeft' : 'chevronRight'} size={15} />Advanced options
		<span class="sm muted adv-summary">
			{preset === 'custom' ? 'Custom size, ' : ''}{netChoice === 'normal'
				? 'Normal network'
				: `Network: ${netText}`}{thermalPreset !== 'off'
				? `, Thermal: ${thermalPreset}`
				: ''}{batteryPreset !== 'off'
				? `, Battery: ${BATTERY_PRESET_SHORT_LABELS[batteryPreset]}`
				: ''}{wifi ? ', USB Wi-Fi' : ''}, {keptText}
		</span>
	</button>
	{#if advOpen}
		<div id="adv" class="adv-grid">
			<fieldset class="stack custom-box g-12">
				<legend class="label custom-legend">Custom size</legend>
				<div class="custom-fields">
					<div class="field">
						<label class="label" for="cpu">vCPU</label><input
							id="cpu"
							class="input num"
							type="number"
							min={CUSTOM_LIMITS.vcpus[0]}
							max={CUSTOM_LIMITS.vcpus[1]}
							bind:value={custom.vcpus}
							oninput={() => (preset = 'custom')}
						/>
					</div>
					<div class="field">
						<label class="label" for="ram">RAM (GB)</label><input
							id="ram"
							class="input num"
							type="number"
							step="0.5"
							min={CUSTOM_LIMITS.memoryGb[0]}
							max={CUSTOM_LIMITS.memoryGb[1]}
							bind:value={custom.memoryGb}
							oninput={() => (preset = 'custom')}
						/>
					</div>
					<div class="field">
						<label class="label" for="disk">Disk (GB)</label><input
							id="disk"
							class="input num"
							type="number"
							min={CUSTOM_LIMITS.diskGb[0]}
							max={CUSTOM_LIMITS.diskGb[1]}
							bind:value={custom.diskGb}
							oninput={() => (preset = 'custom')}
						/>
					</div>
				</div>
				<p class="help {customProblem ? 'err' : ''}">
					{customProblem ||
						[
							minimum,
							targetNode?.capacity
								? `${targetNode.name} has ${targetNode.capacity.cpu_threads} CPU threads.`
								: capacity && capacity.cpu_threads > 0
									? `Compute nodes expose up to ${capacity.cpu_threads} CPU threads. 8 vCPU or less is a good limit.`
									: ''
						]
							.filter(Boolean)
							.join(' ')}
				</p>
			</fieldset>
			<div class="span-full">
				{#if isMac}
					<div class="field">
						<label class="label" for="net-mac">Network</label>
						<select id="net-mac" class="input" disabled aria-describedby="net-mac-help">
							<option value="normal" selected>Normal</option>
						</select>
						<span id="net-mac-help" class="help">
							Network conditions (offline, isolated, slow) aren’t supported on macOS machines.
						</span>
					</div>
				{:else}
					<NetPicker
						id="net"
						opts={netOptions}
						bind:choice={netChoice}
						bind:group={netGroup}
						bind:shaping={netShaping}
						label="Network"
					/>
				{/if}
			</div>
			<div class="field">
				<label class="label" for="thermal-preset">Thermal sensors</label>
				{#if isMac}
					<select id="thermal-preset" class="input" disabled aria-describedby="thermal-help">
						<option value="off" selected>Unavailable on macOS</option>
					</select>
					<span id="thermal-help" class="help">
						Virtual thermal sensors are supported on Linux and Windows machines.
					</span>
				{:else}
					<select
						id="thermal-preset"
						class="input"
						bind:value={thermalPreset}
						aria-describedby="thermal-help"
					>
						<option value="off">Off</option>
						<option value="normal">Normal (CPU 42°C, Ambient 28°C)</option>
						<option value="warm">Warm load (CPU 72°C, Ambient 38°C)</option>
						<option value="throttling">Throttling (CPU 92°C, Ambient 44°C)</option>
						<option value="overheat">Overheat (CPU 105°C, Ambient 55°C)</option>
						<option value="cold">Cold room (CPU 5°C, Ambient -10°C)</option>
					</select>
					<span id="thermal-help" class="help">
						Attaches virtual thermal sensors that can be adjusted live while the machine runs.
					</span>
				{/if}
			</div>
			<div class="field">
				<label class="label" for="battery-preset">Virtual battery</label>
				{#if isMac}
					<select id="battery-preset" class="input" disabled aria-describedby="battery-help">
						<option value="off" selected>Unavailable on macOS</option>
					</select>
					<span id="battery-help" class="help">
						Virtual battery emulation is supported on Linux and Windows machines.
					</span>
				{:else}
					<select
						id="battery-preset"
						class="input"
						bind:value={batteryPreset}
						aria-describedby="battery-help"
					>
						{#each WIZARD_BATTERY_OPTIONS as opt (opt.value)}
							<option value={opt.value}>{opt.label}</option>
						{/each}
					</select>
					<span id="battery-help" class="help">
						Attaches a virtual battery and AC adapter whose charge, power state, and wear adjust
						live while the machine runs.
					</span>
				{/if}
			</div>
			<div class="field">
				<label class="label" for="wifi-passthrough">USB Wi-Fi</label>
				{#if isMac}
					<select id="wifi-passthrough" class="input" disabled aria-describedby="wifi-help">
						<option value="off" selected>Unavailable on macOS</option>
					</select>
					<span id="wifi-help" class="help">
						Physical USB Wi-Fi passthrough is supported on Linux and Windows machines.
					</span>
				{:else}
					<select
						id="wifi-passthrough"
						class="input {wifiProblem ? 'bad' : ''}"
						value={wifi ? 'on' : 'off'}
						onchange={(e) => (wifi = e.currentTarget.value === 'on')}
						aria-invalid={!!wifiProblem || undefined}
						aria-describedby="wifi-help"
					>
						<option value="off">Off</option>
						<option value="on" disabled={wifiOptions !== undefined && !wifiOptions.available}>
							{wifiOptions
								? wifiOptions.available
									? `Attach USB Wi-Fi adapter (${wifiOptions.available_count} free)`
									: 'Attach USB Wi-Fi adapter (none free)'
								: 'Attach available USB Wi-Fi adapter'}
						</option>
					</select>
					<span id="wifi-help" class="help {wifiProblem ? 'err' : ''}">
						{wifiProblem ||
							(wifiOptions && !wifiOptions.available && wifiOptions.reason
								? wifiOptions.reason
								: 'Passes a physical USB Wi-Fi dongle from the compute node straight into the guest with Secure Boot intact.')}
					</span>
				{/if}
			</div>
			<div class="field">
				<label class="label" for="exp">Delete automatically</label>
				<select id="exp" class="input" bind:value={expiry} aria-describedby="exp-help">
					<option value="never">Never</option>
					<option value="1">After 1 day</option>
					<option value="7">After 7 days</option>
					<option value="30">After 30 days</option>
					<option value="custom">After…</option>
				</select>
				{#if expiry === 'custom'}
					<div class="row g-8 exp-custom">
						<input
							id="exp-days"
							class="input num exp-days {expiryProblem ? 'bad' : ''}"
							type="number"
							min={EXPIRY_LIMITS[0]}
							max={EXPIRY_LIMITS[1]}
							step="1"
							bind:value={expiryCustom}
							aria-label="Days until it deletes itself"
							aria-invalid={!!expiryProblem || undefined}
							aria-describedby="exp-help"
						/>
						<span class="sm muted">days</span>
					</div>
				{/if}
				<span id="exp-help" class="help {expiryProblem ? 'err' : ''}">
					{expiryProblem ||
						(expiryDays === null
							? 'Kept until you delete it.'
							: `Deleted with its snapshots ${expiryDays === 1 ? 'a day' : `${expiryDays} days`} after it’s created. Change it later on its page.`)}
				</span>
			</div>
		</div>
	{/if}
</div>

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.step-sub {
		margin-top: 4px;
	}
	.size-wrap :global(.size-grid) {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(230px, 100%), 1fr));
		gap: 12px;
	}
	.placement-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(260px, 100%), 1fr));
		gap: 16px;
		align-items: start;
	}
	.label-chips {
		flex-wrap: wrap;
		margin-bottom: 4px;
	}
	.label-chip {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		padding: 4px 10px;
		border-radius: 999px;
		border: 1px solid var(--border);
		background: var(--background);
		color: var(--muted-foreground);
		font-size: 12px;
		cursor: pointer;
		transition:
			background-color 120ms ease,
			border-color 120ms ease,
			color 120ms ease;
	}
	.label-chip:hover:not(:disabled) {
		border-color: var(--foreground);
		color: var(--foreground);
	}
	.label-chip.active {
		background: var(--secondary);
		border-color: var(--foreground);
		color: var(--foreground);
		font-weight: 500;
	}
	.label-chip:disabled {
		opacity: 0.85;
		cursor: default;
	}
	@media (prefers-reduced-motion: reduce) {
		.label-chip {
			transition: none;
		}
	}
	.legend {
		gap: 16px;
		font-size: 12.5px;
		color: var(--muted-foreground);
	}
	.adv-toggle {
		align-self: flex-start;
		padding-left: 8px;
		flex-wrap: wrap;
		justify-content: flex-start;
		white-space: normal;
		height: auto;
		min-height: var(--control-height);
		padding-block: 6px;
		text-align: left;
		line-height: 1.3;
		max-width: 100%;
	}
	.adv-summary {
		font-weight: 400;
	}
	.adv-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
		gap: 20px;
	}
	.custom-box {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 14px 16px 16px;
		margin: 0;
		grid-column: 1 / -1;
	}
	.custom-legend {
		padding: 0 6px;
	}
	.custom-fields {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: 12px;
	}
	.span-full {
		grid-column: 1 / -1;
	}
	.exp-custom {
		margin-top: 6px;
	}
	.exp-days {
		width: 96px;
	}
</style>
