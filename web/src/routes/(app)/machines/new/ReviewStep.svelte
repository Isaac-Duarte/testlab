<script lang="ts">
	// Step 4 of the new-machine wizard: name the machine(s), optionally pick a batch count,
	// and review every choice before submitting.
	import type { Group } from '#lib/api/types/Group.js';
	import type { Image } from '#lib/api/types/Image.js';
	import type { MachineVisibility } from '#lib/api/types/MachineVisibility.js';
	import type { Resources } from '#lib/api/types/Resources.js';
	import { BATTERY_PRESET_SHORT_LABELS, type WizardBatteryPreset } from '#lib/domain/battery.js';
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
		tagsRaw = $bindable(''),
		parsedTags = [],
		tagsProblem = '',
		visibility = $bindable<MachineVisibility>('private'),
		groupId = $bindable(''),
		availableGroups = [],
		visibilityProblem = '',
		effectiveNodeLabels = [],
		os,
		base,
		isIsoBoot = false,
		selectedIso = undefined,
		isoHardwareSummary = '',
		resources,
		diskGib,
		netChoice,
		netText,
		thermalPreset = 'off',
		batteryPreset = 'off',
		wifi = false,
		wifiProblem = '',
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
		tagsRaw?: string;
		parsedTags?: string[];
		tagsProblem?: string;
		visibility?: MachineVisibility;
		groupId?: string;
		availableGroups?: Group[];
		visibilityProblem?: string;
		effectiveNodeLabels?: string[];
		os: OsChoice;
		base: Image | undefined;
		isIsoBoot?: boolean;
		selectedIso?: BootableIsoOption;
		isoHardwareSummary?: string;
		resources: Resources;
		diskGib: number;
		netChoice: NetChoice;
		netText: string;
		thermalPreset?: 'off' | 'normal' | 'warm' | 'throttling' | 'overheat' | 'cold';
		batteryPreset?: WizardBatteryPreset;
		wifi?: boolean;
		wifiProblem?: string;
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
			v:
				effectiveNodeLabels.length > 0
					? `${nodeLabel} · labels: ${effectiveNodeLabels.join(', ')}`
					: nodeLabel,
			step: 2
		},
		{
			k: 'Options',
			v: `${netChoice === 'normal' ? 'Normal network' : `Network: ${netText}`}${thermalPreset !== 'off' ? `, Thermal: ${thermalPreset}` : ''}${batteryPreset !== 'off' ? `, Battery: ${BATTERY_PRESET_SHORT_LABELS[batteryPreset]}` : ''}${wifi ? ', USB Wi-Fi' : ''}, ${expiryDays === null ? 'kept until you delete it' : keptText}`,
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

<div class="meta-grid">
	<div class="field">
		<label class="label" for="mvis">Visibility</label>
		<select id="mvis" class="input" bind:value={visibility} aria-describedby="mvis-help">
			<option value="private">Private (only you)</option>
			{#if availableGroups.length > 0}
				<option value="group">Group</option>
			{/if}
			<option value="everyone">Everyone</option>
		</select>
		{#if visibility === 'group'}
			<select
				id="mgroup"
				class="input mgroup-select {visibilityProblem ? 'bad' : ''}"
				bind:value={groupId}
				aria-label="Project group"
				aria-invalid={!!visibilityProblem || undefined}
			>
				{#each availableGroups as g (g.id)}
					<option value={g.id}>{g.name}</option>
				{/each}
			</select>
		{/if}
		<span id="mvis-help" class="help {visibilityProblem ? 'err' : ''}">
			{visibilityProblem ||
				(visibility === 'private'
					? 'Only you and admins can see or control this machine. Share later from its page.'
					: visibility === 'group'
						? 'Visible to every member of the selected group.'
						: 'Visible to everyone signed in to this lab.')}
		</span>
	</div>

	<div class="field">
		<label class="label" for="mtags">Tags <span class="opt">(optional)</span></label>
		<input
			id="mtags"
			class="input mono {tagsProblem ? 'bad' : ''}"
			bind:value={tagsRaw}
			placeholder="qa, release-2.4, edr"
			spellcheck="false"
			aria-invalid={!!tagsProblem || undefined}
			aria-describedby="mtags-help"
		/>
		<span id="mtags-help" class="help {tagsProblem ? 'err' : ''}">
			{tagsProblem ||
				(parsedTags.length > 0
					? `${parsedTags.length} ${parsedTags.length === 1 ? 'tag' : 'tags'}: ${parsedTags.join(', ')}`
					: 'Comma-separated lowercase tags for filtering (up to 16).')}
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

{#if wifiProblem}
	<div class="note bad" role="alert">
		<Icon name="warning" />
		<span>{wifiProblem}</span>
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
	.meta-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(240px, 100%), 1fr));
		gap: 12px 16px;
		align-items: start;
	}
	.mgroup-select {
		margin-top: 6px;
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
