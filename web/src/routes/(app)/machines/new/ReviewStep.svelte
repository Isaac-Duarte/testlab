<script lang="ts">
	// Step 4 of the new-machine wizard: name the machine(s), optionally pick a batch count,
	// and review every choice before submitting.
	import type { Image } from '#lib/api/types/Image.js';
	import type { Resources } from '#lib/api/types/Resources.js';
	import type { Cost } from '#lib/domain/capacity.js';
	import { readyIn, type OsChoice } from '#lib/domain/catalog.js';
	import { gb } from '#lib/domain/format.js';
	import { osFamilyLabel } from '#lib/domain/images.js';
	import type { NameCheck } from '#lib/domain/names.js';
	import type { NetChoice } from '#lib/domain/network.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import type { BootableIsoOption } from './wizard.svelte.js';

	let {
		finalName,
		nameTouched = $bindable(),
		name = $bindable(),
		nameCheck,
		count = $bindable(),
		batchMax,
		n,
		countProblem,
		os,
		base,
		isIsoBoot = false,
		selectedIso = undefined,
		isoHardwareSummary = '',
		resources,
		diskGib,
		netChoice,
		netText,
		expiryDays,
		keptText,
		nodeLabel,
		softwareSummary,
		hasSelectedPacks,
		cleanSnap,
		said,
		cost,
		fitCount,
		submitError,
		ongo,
		onsubmit
	}: {
		finalName: string;
		nameTouched: boolean;
		name: string;
		nameCheck: NameCheck;
		count: number;
		batchMax: number;
		n: number;
		countProblem: string;
		os: OsChoice;
		base: Image | undefined;
		isIsoBoot?: boolean;
		selectedIso?: BootableIsoOption;
		isoHardwareSummary?: string;
		resources: Resources;
		diskGib: number;
		netChoice: NetChoice;
		netText: string;
		expiryDays: number | null;
		keptText: string;
		nodeLabel: string;
		softwareSummary: string;
		hasSelectedPacks: boolean;
		cleanSnap: boolean;
		said: string;
		cost: Cost;
		fitCount: number;
		submitError: unknown;
		ongo: (step: number) => void;
		onsubmit: () => void;
	} = $props();

	const rows = $derived([
		{
			k: 'Operating system',
			v:
				isIsoBoot && selectedIso
					? `Boot from ISO: ${selectedIso.image.name} (${osFamilyLabel(selectedIso.os)})`
					: base
						? `${os.name}, from the base image ${base.name}`
						: os.name,
			step: 1
		},
		...(isIsoBoot
			? [
					{
						k: 'Hardware',
						v: isoHardwareSummary,
						step: 1
					}
				]
			: []),
		{
			k: 'Size',
			v: `${gb(resources.memory_mib)} RAM, ${resources.vcpus} vCPU, disk up to ${diskGib} GB${n > 1 ? ', each' : ''}`,
			step: 2
		},
		{
			k: 'Compute node',
			v: nodeLabel,
			step: 2
		},
		{
			k: 'Options',
			v: `${netChoice === 'normal' ? 'Normal network' : `Network: ${netText}`}, ${expiryDays === null ? 'kept until you delete it' : keptText}`,
			step: 2
		},
		...(isIsoBoot
			? []
			: [
					{ k: 'Software packs', v: softwareSummary, step: 3 },
					{
						k: 'Clean snapshot',
						v: cleanSnap
							? hasSelectedPacks
								? 'Before software packs install'
								: 'When it’s ready'
							: 'Not taken',
						step: 3
					}
				])
	]);
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Review and name</h2>
</div>

<div class="name-row">
	<div class="field name-field">
		<label class="label" for="mname">
			{n > 1 ? 'Base name' : 'Machine name'} <span class="opt">(required)</span>
		</label>
		<input
			id="mname"
			class="input mono {nameTouched && !nameCheck.ok ? 'bad' : ''}"
			value={finalName}
			oninput={(e) => {
				nameTouched = true;
				name = e.currentTarget.value;
			}}
			aria-invalid={!nameCheck.ok}
			aria-describedby="mname-help"
			spellcheck="false"
			autocomplete="off"
		/>
		<span id="mname-help" class="help {nameCheck.ok ? 'ok' : 'err'}" aria-live="polite">
			<Icon name={nameCheck.ok ? 'check' : 'warning'} size={14} />{nameCheck.message}
			{#if !nameCheck.ok && nameCheck.suggestion}
				<button
					type="button"
					class="link-btn"
					onclick={() => {
						nameTouched = true;
						name = nameCheck.ok ? name : (nameCheck.suggestion ?? name);
					}}
				>
					Use it
				</button>
			{/if}
		</span>
	</div>
	<div class="field count-field">
		<label class="label" for="count">How many</label>
		<input
			id="count"
			class="input num {countProblem ? 'bad' : ''}"
			type="number"
			min="1"
			max={isIsoBoot ? 1 : batchMax}
			step="1"
			disabled={isIsoBoot}
			bind:value={count}
			aria-invalid={!!countProblem || undefined}
			aria-describedby="count-help"
		/>
		<span id="count-help" class="help {countProblem ? 'err' : ''}">
			{isIsoBoot
				? 'One at a time for ISO installs'
				: countProblem || (n > 1 ? `${n} identical machines` : `Up to ${batchMax} at once`)}
		</span>
	</div>
</div>

<dl class="review-list">
	{#each rows as r, i (r.k)}
		<div class="review-row" class:row-sep={i > 0}>
			<dt class="sm muted">{r.k}</dt>
			<dd class="review-val wrap-any">{r.v}</dd>
			<dd class="chg">
				<button
					type="button"
					class="btn btn-gh btn-sm"
					onclick={() => ongo(r.step)}
					aria-label="Change {r.k.toLowerCase()}"
				>
					Change
				</button>
			</dd>
		</div>
	{/each}
</dl>

<div class="note">
	<span>
		<b class="semi">What happens next:</b>
		{#if isIsoBoot && selectedIso}
			Creates a blank {diskGib} GB disk, attaches {selectedIso.image.name}, and starts the machine.
			Open the console to install the OS.
		{:else}
			{said ? `${said.charAt(0).toUpperCase()}${said.slice(1)}. ` : ''}{readyIn(
				os.minutes,
				os.fromCatalog
			)}{os.os === 'windows' && base?.custom?.boot_mode !== 'raw'
				? ', including one automatic restart'
				: ''}; you can close this tab.
		{/if}
	</span>
</div>

{#if !cost.fits}
	<div class="note bad" role="alert">
		<Icon name="warning" />
		<span>
			{#if n > 1}{fitCount === 0 ? `None of the ${n} fit.` : `Only ${fitCount} of ${n} fit.`}{/if}
			{cost.line}
			{#if n > 1 && fitCount > 0}<button
					type="button"
					class="link-btn"
					onclick={() => (count = fitCount)}
				>
					Create {fitCount} instead
				</button>{/if}
		</span>
	</div>
{/if}

{#if submitError}
	<ErrorNote error={submitError} context="Couldn’t create {finalName}" onretry={onsubmit} />
{/if}

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.name-row {
		display: flex;
		gap: 12px 16px;
		flex-wrap: wrap;
		align-items: flex-start;
	}
	.name-field {
		flex: 1 1 280px;
		max-width: 460px;
	}
	.count-field {
		flex: 0 0 120px;
	}
	.review-list {
		margin: 0;
		border: 1px solid var(--border);
		border-radius: 10px;
		overflow: hidden;
	}
	.review-row {
		display: grid;
		grid-template-columns: 160px minmax(0, 1fr) auto;
		gap: 12px;
		align-items: center;
		padding: 12px 16px;
	}
	.row-sep {
		border-top: 1px solid var(--border);
	}
	.review-val,
	.review-row .chg {
		margin: 0;
	}
	/* Phones: the value goes under its label and Change, instead of a sliver between them. */
	@media (max-width: 640px) {
		.review-row {
			grid-template-columns: minmax(0, 1fr) auto;
			gap: 4px 12px;
		}
		.review-row dd:not(.chg) {
			grid-column: 1 / -1;
			grid-row: 2;
		}
	}
</style>
