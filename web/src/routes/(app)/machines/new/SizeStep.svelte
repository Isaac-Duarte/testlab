<script lang="ts">
	// Step 2 of the new-machine wizard: pick a size preset and optional hardware, network,
	// and automatic expiry settings.
	import { RadioGroup } from 'bits-ui';
	import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
	import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
	import type { SizePreset } from '#lib/api/types/SizePreset.js';
	import { tartNode, type Cost } from '#lib/domain/capacity.js';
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
		expiry = $bindable(),
		expiryCustom = $bindable(),
		nodeId = $bindable(''),
		nodeOptions = [],
		os,
		presetCosts,
		cost,
		capacity,
		capacityError,
		onretryCapacity,
		netOptions,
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
		expiry: ExpiryOption;
		expiryCustom: number;
		nodeId?: string;
		nodeOptions?: NodeCompatibility[];
		os: OsChoice;
		presetCosts: { p: PresetInfo; cost: Cost }[];
		cost: Cost;
		capacity: HostCapacity | undefined;
		capacityError: unknown;
		onretryCapacity: () => void;
		netOptions: NetworkOptions | undefined;
		netText: string;
		customProblem: string;
		minimum: string | null;
		expiryDays: number | null;
		expiryProblem: string;
		keptText: string;
	} = $props();

	const isMac = $derived(os.os === 'mac_os');
	const macNode = $derived(tartNode(capacity));
	const selectedNode = $derived(nodeId ? capacity?.nodes.find((n) => n.id === nodeId) : undefined);
	const targetNode = $derived(selectedNode ?? (isMac ? macNode : undefined));
	const providerLabel = (provider: ProviderKind) => (provider === 'tart' ? 'macOS' : 'Linux KVM');
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Choose a size</h2>
	<p class="sm muted step-sub">
		{targetNode
			? isMac
				? `RAM and VM slots come from ${targetNode.name}.`
				: `RAM comes from ${targetNode.name}.`
			: isMac
				? 'RAM and VM slots come from the connected Mac node.'
				: 'RAM comes from the shared host.'} Each bar shows what the size would take. <LearnMore
			page="sizes"
			about="sizes and quotas"
		/>
	</p>
</div>

{#if capacityError}
	<ErrorNote
		error={capacityError}
		context="Couldn’t check how much room the host has"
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
				: 'the host'}
	</span>
	<span><span class="key m-add stripes"></span>This machine would add</span>
	<span><span class="key free"></span>Free</span>
</div>

{#if nodeOptions.length > 0}
	<div class="field" style="max-width:420px">
		<label class="label" for="target-node">
			Target compute node <span class="opt">(optional)</span>
		</label>
		<select id="target-node" class="input" bind:value={nodeId}>
			<option value="">Automatic placement (best available node)</option>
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
				: `Network: ${netText}`}, {keptText}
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
								: capacity
									? `The host has ${capacity.cpu_threads} CPU threads, shared by all machines. 8 vCPU or less is a good limit.`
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
		grid-template-columns: repeat(auto-fill, minmax(230px, 1fr));
		gap: 12px;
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
