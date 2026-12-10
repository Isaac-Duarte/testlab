<script lang="ts">
	// Profile picker and install action on the machine's Agent tab when the agent is not
	// installed (or failed): handles both automatic installs and starting a guided checklist.
	import type { AgentState } from '#lib/api/types/AgentState.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineAgent } from '#lib/api/types/MachineAgent.js';
	import { agentProfilesQuery, installAgent, setGuidedStep } from '#lib/data/agent.svelte.js';
	import { methodLabel, noStepsText, osName, usableProfiles } from '#lib/domain/agent.js';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let {
		m,
		agent,
		agentState,
		canAct,
		why,
		isAdmin,
		onmakeimage
	}: {
		m: Machine;
		agent: MachineAgent;
		agentState: AgentState;
		canAct: boolean;
		why: string;
		isAdmin: boolean;
		onmakeimage?: () => void;
	} = $props();

	const FIRST_BOOT_HELP =
		'Installs without registering. Each machine made from this one’s base image registers as its own device on its first boot (ONLYSTARTONBOOT=1). Then make the base image while this machine runs, without restarting it.';

	const profiles = agentProfilesQuery();
	const os = $derived(osName(m.os));
	const usable = $derived(usableProfiles(profiles.data, m.os));

	let pickedId = $state<string | null>(null);
	let firstBoot = $state(false);
	let saving = $state(false);
	let installing = $state(false);

	const profileId = $derived(
		pickedId ??
			usable.find((p) => p.id === (agent.profile_id ?? m.agent_profile_id))?.id ??
			usable[0]?.id ??
			''
	);
	const picked = $derived(usable.find((p) => p.id === profileId));
	const pickedMethod = $derived(picked?.methods[m.os]);

	/** Members don't get a profile's steps from the list; attaching the profile fetches them. */
	async function startGuided() {
		if (!picked) return;
		saving = true;
		await setGuidedStep(m, picked.id, 0, false);
		saving = false;
	}
	async function startInstall() {
		if (!picked || installing) return;
		installing = true;
		await installAgent(m, picked.id, picked.name, m.os === 'windows' && firstBoot);
		installing = false;
	}
</script>

<hr class="rule" />
{#if profiles.isPending}
	<Skeleton h="60px" />
{:else if usable.length === 0}
	<p class="sm muted">
		No agent profile supports {os} yet. An admin can add one under
		<a href="/agents">Agent profiles</a>.
	</p>
{:else}
	<div class="field picker-field">
		<label class="label" for="ag-prof">Agent profile</label>
		<select
			id="ag-prof"
			class="input"
			value={profileId}
			onchange={(e) => (pickedId = e.currentTarget.value)}
			disabled={!canAct}
		>
			{#each usable as p (p.id)}<option value={p.id}>
					{p.name}{p.tenant ? ` (${p.tenant})` : ''}, {methodLabel(
						p.methods[m.os].method
					).toLowerCase()}
				</option>{/each}
		</select>
		<span class="help">Sets the ControlUp tenant it reports to.</span>
	</div>

	{#if pickedMethod?.method === 'automatic' && picked}
		<div class="note info">
			<Icon name="snapshot" /><span>
				Takes a <b class="mono semi">before-agent</b> snapshot first, then installs. About a minute; the
				machine keeps running.
			</span>
		</div>
		{#if m.os === 'windows'}
			<fieldset class="stack base-image" disabled={!canAct}>
				<legend class="label">For a base image</legend>
				<label class="check" for="ag-firstboot">
					<input id="ag-firstboot" type="checkbox" bind:checked={firstBoot} />
					<span>
						<span class="label">Start on first boot</span>
						<span class="help boot-help">{FIRST_BOOT_HELP}</span>
					</span>
				</label>
				{#if onmakeimage}
					<span class="xs muted">
						Next: <button type="button" class="linkish" onclick={onmakeimage}>
							Make base image…
						</button>
						<LearnMore page="fromMachine" about="the agent in a base image" />
					</span>
				{:else}
					<span class="xs muted">
						<LearnMore page="fromMachine" about="the agent in a base image" />
					</span>
				{/if}
			</fieldset>
		{/if}
		<div class="row">
			{#if why}
				<Tip text={why}>
					<button type="button" class="btn btn-pri" disabled>
						{agentState === 'failed' ? 'Try installing again' : 'Install agent'}
					</button>
				</Tip>
			{:else}
				<button
					type="button"
					class="btn btn-pri"
					disabled={installing}
					onclick={() => void startInstall()}
				>
					{installing
						? 'Starting…'
						: agentState === 'failed'
							? 'Try installing again'
							: 'Install agent'}
				</button>
			{/if}
		</div>
	{:else if pickedMethod?.method === 'guided' && picked}
		<p class="sm muted">
			This profile uses guided steps: install the agent inside the machine and tick each step here.
		</p>
		{#if isAdmin && pickedMethod.steps.length === 0}
			<div class="note warn"><Icon name="warning" /><span>{noStepsText()}</span></div>
		{:else}
			<div class="row">
				<button
					type="button"
					class="btn btn-pri"
					disabled={!canAct || saving}
					onclick={startGuided}
				>
					Show the steps
				</button>
				{#if !canAct}<span class="xs muted">
						Only the owner and admins can do this on an unshared machine.
					</span>{/if}
			</div>
		{/if}
	{/if}
{/if}

<style>
	.picker-field {
		max-width: 420px;
	}
	.base-image {
		gap: 8px;
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
		margin: 0;
	}
	.boot-help {
		display: block;
		margin-top: 2px;
	}
	.linkish {
		background: none;
		border: 0;
		padding: 0;
		font: inherit;
		color: var(--primary);
		text-decoration: underline;
		cursor: pointer;
	}
</style>
