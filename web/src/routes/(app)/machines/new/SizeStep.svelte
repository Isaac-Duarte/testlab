<script lang="ts">
	// Step 2 of the new-machine wizard: pick a size preset and optional hardware, network,
	// and automatic expiry settings.
	import { RadioGroup } from 'bits-ui';
	import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
	import type { SizePreset } from '#lib/api/types/SizePreset.js';
	import type { Cost } from '#lib/domain/capacity.js';
	import { CUSTOM_LIMITS, PRESETS, presetBlurb, type OsChoice } from '#lib/domain/catalog.js';
	import { gb } from '#lib/domain/format.js';
	import { EXPIRY_LIMITS } from '#lib/domain/lifecycle.js';
	import type { NetChoice } from '#lib/domain/network.js';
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
		gpuWanted = $bindable(),
		netChoice = $bindable(),
		netGroup = $bindable(),
		netShaping = $bindable(),
		expiry = $bindable(),
		expiryCustom = $bindable(),
		os,
		presetCosts,
		cost,
		capacity,
		capacityError,
		onretryCapacity,
		netOptions,
		netText,
		gpu,
		gpuAllowed,
		customProblem,
		minimum,
		expiryDays,
		expiryProblem,
		keptText
	}: {
		preset: SizePreset;
		custom: { vcpus: number; memoryGb: number; diskGb: number };
		advOpen: boolean;
		gpuWanted: boolean;
		netChoice: NetChoice;
		netGroup: string;
		netShaping: NetShaping;
		expiry: ExpiryOption;
		expiryCustom: number;
		os: OsChoice;
		presetCosts: { p: PresetInfo; cost: Cost }[];
		cost: Cost;
		capacity: HostCapacity | undefined;
		capacityError: unknown;
		onretryCapacity: () => void;
		netOptions: NetworkOptions | undefined;
		netText: string;
		gpu: boolean;
		gpuAllowed: boolean;
		customProblem: string;
		minimum: string | null;
		expiryDays: number | null;
		expiryProblem: string;
		keptText: string;
	} = $props();
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Choose a size</h2>
	<p class="sm muted step-sub">
		RAM comes from the shared host. Each bar shows what the size would take. <LearnMore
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
	<span><span class="key m-used"></span>Already in use on the host</span>
	<span><span class="key m-add stripes"></span>This machine would add</span>
	<span><span class="key free"></span>Free</span>
</div>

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
				: `Network: ${netText}`}, graphics card {gpu ? 'on' : 'off'}, {keptText}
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
							capacity
								? `The host has ${capacity.cpu_threads} CPU threads, shared by all machines. 8 vCPU or less is a good limit.`
								: ''
						]
							.filter(Boolean)
							.join(' ')}
				</p>
			</fieldset>
			<div class="field">
				<label class="check" for="gpu">
					<input
						id="gpu"
						type="checkbox"
						checked={gpu}
						disabled={!!os.gpu || !gpuAllowed}
						onchange={(e) => (gpuWanted = e.currentTarget.checked)}
					/>
					<span>
						<span class="label">Use the shared graphics card</span>
						<span class="help help-block">
							{#if os.gpu}Always on for GPU desktops.
							{:else if !gpuAllowed}Only Linux machines can use it for now.
							{:else}Smoother 3D and video.{/if}
							{#if capacity?.gpu}{gb(capacity.gpu.memory_total_mib - capacity.gpu.memory_used_mib)} of
								its memory is free.{:else if capacity}This host has no graphics card.{/if}
						</span>
					</span>
				</label>
			</div>
			<div class="span-full">
				<NetPicker
					id="net"
					opts={netOptions}
					bind:choice={netChoice}
					bind:group={netGroup}
					bind:shaping={netShaping}
					label="Network"
				/>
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
	.help-block {
		display: block;
		margin-top: 2px;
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
