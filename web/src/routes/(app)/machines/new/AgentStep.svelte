<script lang="ts">
	// Step 3 of the new-machine wizard: choose a ControlUp agent profile (or none)
	// and whether to take the initial clean snapshot.
	import { RadioGroup } from 'bits-ui';
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import type { Image } from '#lib/api/types/Image.js';
	import { methodLabel } from '#lib/domain/agent.js';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		agentChoice,
		onpickAgent,
		cleanSnap = $bindable(),
		os,
		base,
		baseAgent,
		profiles,
		usable,
		onlyProfile,
		profilesPending,
		profilesError,
		onretryProfiles
	}: {
		agentChoice: string;
		onpickAgent: (id: string) => void;
		cleanSnap: boolean;
		os: OsChoice;
		base: Image | undefined;
		baseAgent: boolean;
		profiles: AgentProfile[];
		usable: AgentProfile[];
		onlyProfile: AgentProfile | undefined;
		profilesPending: boolean;
		profilesError: unknown;
		onretryProfiles: () => void;
	} = $props();
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">ControlUp agent</h2>
	<p class="sm muted step-sub">
		Installed after setup. The machine appears in ControlUp about a minute after it’s ready.
	</p>
</div>

{#if profilesError}
	<ErrorNote
		error={profilesError}
		context="Couldn’t load the agent profiles"
		onretry={onretryProfiles}
	/>
{/if}

{#if baseAgent}
	{#if base?.custom?.agent_first_boot === false}
		<div class="note warn" role="note">
			<Icon name="warning" /><span>
				The base image {base?.name} has the ControlUp agent, but it had already started on {base
					?.custom?.source_machine_name} before the image was made. It may not register as a new device.
			</span>
		</div>
	{:else}
		<div class="note info" role="note">
			<Icon name="info" /><span>
				The base image {base?.name} already has the ControlUp agent. It registers on this machine’s first
				boot; no need to install it again.
			</span>
		</div>
	{/if}
{:else if !profilesError && !profilesPending && usable.length === 0}
	<div class="note info">
		<Icon name="info" /><span>
			No agent profile supports {os.name} yet. An admin can add one under Agent profiles.
		</span>
	</div>
{/if}

<div class="agent-wrap">
	<RadioGroup.Root
		bind:value={() => agentChoice, (v) => onpickAgent(v)}
		aria-label="ControlUp agent"
		class="agent-grid"
	>
		{#each profiles as p (p.id)}
			{@const method = p.methods[os.os].method}
			{#if method === 'off'}
				<div class="tile off" role="radio" aria-checked="false" aria-disabled="true">
					<span class="tile-title">{p.name}</span>
					<span class="sm muted">Not available on {os.name}.</span>
				</div>
			{:else}
				<RadioGroup.Item value={p.id} class="tile">
					<span class="tile-top">
						<span class="tile-title">{p.name}</span><span class="radio">
							<span></span>
						</span>
					</span>
					{#if p.tenant}<span class="sm muted">Reports to {p.tenant}.</span>{/if}
					<span class="chip self-start">{methodLabel(method)}</span>
					<span class="xs muted">
						{method === 'automatic'
							? 'Installed after the clean snapshot, so clean has no agent.'
							: 'Follow the steps on the machine’s Agent tab.'}
					</span>
				</RadioGroup.Item>
			{/if}
		{/each}
		<RadioGroup.Item value="none" class="tile">
			<span class="tile-top">
				<span class="tile-title">No agent</span><span class="radio">
					<span></span>
				</span>
			</span>
			<span class="sm muted">Install it later from the Agent tab if needed.</span>
		</RadioGroup.Item>
	</RadioGroup.Root>
</div>

{#if onlyProfile}
	<span class="help">Using {onlyProfile.name}, the only profile for {os.name}.</span>
{:else if usable.length > 0}
	<span class="help">A profile is a tenant and registration code set up by an admin.</span>
{/if}

<label class="check boxed" for="snap">
	<input id="snap" type="checkbox" bind:checked={cleanSnap} />
	<span>
		<span class="label">Take the clean snapshot</span>
		<span class="help snap-help">
			{baseAgent
				? 'The machine right after setup, with the agent from the base image, before your changes.'
				: 'The machine right after setup, before the agent and your changes.'} Reset to clean returns
			to it.
		</span>
	</span>
</label>

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.step-sub {
		margin-top: 4px;
	}
	.agent-wrap :global(.agent-grid) {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
		gap: 12px;
	}
	.tile-top {
		display: flex;
		justify-content: space-between;
		width: 100%;
		gap: 8px;
	}
	.tile-title {
		font-weight: 600;
		font-size: 15px;
	}
	.snap-help {
		display: block;
		margin-top: 2px;
	}
</style>
