<script lang="ts">
	// The machine's ControlUp agent tab: displays current status and facts, delegates
	// installation, guided checklists, logs, and confirmation dialogs to focused children.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { checkAgent, installAgent, machineAgentQuery } from '#lib/data/agent.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { AGENT_JOB_KINDS, methodLabel } from '#lib/domain/agent.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import AgentBadge from './AgentBadge.svelte';
	import AgentDialogs from './AgentDialogs.svelte';
	import AgentGuidedSteps from './AgentGuidedSteps.svelte';
	import AgentInstallSection from './AgentInstallSection.svelte';
	import AgentLogsPanel from './AgentLogsPanel.svelte';

	let {
		m,
		canAct,
		onmakeimage
	}: {
		m: Machine;
		canAct: boolean;
		/** Open "Make base image…" (only when the user may make one from this machine). */
		onmakeimage?: () => void;
	} = $props();

	const session = getSession();
	const agent = machineAgentQuery(() => m.id);
	const a = $derived(agent.data);
	const agentState = $derived(a?.state ?? m.agent_state);

	// Refresh when an agent-related job on this machine changes state or agent_state moves.
	const sig = $derived(
		Object.values(jobs.byId)
			.filter((j) => j.machine_id === m.id && AGENT_JOB_KINDS.has(j.kind))
			.map((j) => `${j.id}:${j.state}`)
			.sort()
			.join('|') + `#${m.agent_state}`
	);
	let lastSig: string | undefined;
	$effect(() => {
		const s = sig;
		if (lastSig !== undefined && s !== lastSig) untrack(() => void agent.refetch());
		lastSig = s;
	});

	const job = $derived(jobs.activeFor(m.id));
	const running = $derived(m.state === 'running');
	const why = $derived(
		!canAct
			? 'Only the owner and admins can change the agent on an unshared machine.'
			: job
				? 'Wait for the current job to finish.'
				: !running
					? 'Start the machine first.'
					: ''
	);
	const guided = $derived(!!a && a.method === 'guided' && !!a.profile_id);

	let uninstallOpen = $state(false);
	let restartOpen = $state(false);

	// No profile yet: the picker below says which one; "Agent profile: None" above it only adds noise.
	const facts = $derived(
		a
			? ([
					...(a.profile_id
						? [
								['Agent profile', a.profile_name ?? 'Unknown'],
								['Install method', methodLabel(a.method)]
							]
						: []),
					['Version', a.version ?? m.agent_version ?? 'Not known'],
					['Service', a.service ?? 'Not checked yet'],
					[
						'Last checked',
						a.checked_at ? `${dateTime(a.checked_at)} (${ago(a.checked_at)})` : 'Never',
						a.checked_at ? utcTitle(a.checked_at) : undefined
					]
				] as [string, string, string?][])
			: []
	);
</script>

{#snippet action(label: string, cls: string, run: () => void, disabled = false)}
	{#if why}
		<Tip text={why}><button type="button" class="btn {cls}" disabled>{label}</button></Tip>
	{:else}
		<button type="button" class="btn {cls}" {disabled} onclick={run}>{label}</button>
	{/if}
{/snippet}

<div class="split">
	<section class="card pad grow stack g-18" aria-labelledby="agent-tab-t">
		<div class="between">
			<h2 id="agent-tab-t" class="sec-title">ControlUp agent</h2>
			<AgentBadge state={agentState} version={a?.version ?? m.agent_version} />
		</div>

		{#if agent.isPending}
			<Skeleton h="120px" />
		{:else if agent.isError}
			<ErrorNote
				error={agent.error}
				context="Couldn’t load the agent’s status"
				onretry={() => agent.refetch()}
			/>
		{:else if a}
			{#if a.starts_on_next_boot}
				<div class="note info firstboot-note" role="status">
					<Icon name="info" />
					<div class="stack g-8 min-0">
						<span>
							<strong>Installed. Starts on the next restart.</strong> It registers with ControlUp
							when this machine{onmakeimage ? ', or each machine made from its base image,' : ''} next
							boots.{onmakeimage ? ' For a base image, make it before restarting.' : ''}
						</span>
						<div class="row g-8">
							{#if onmakeimage}<button type="button" class="btn btn-sec" onclick={onmakeimage}>
									Make base image…
								</button>{/if}
							{@render action('Restart now…', 'btn-gh', () => (restartOpen = true))}
						</div>
					</div>
				</div>
			{:else if a.message}
				<p class="sm {agentState === 'failed' ? 'err-text' : 'muted'}" role="status">
					{a.message}
				</p>
			{/if}

			<dl class="facts">
				{#each facts as [k, v, title] (k)}
					<div>
						<dt class="muted">{k}</dt>
						<dd {title}>{v}</dd>
					</div>
				{/each}
			</dl>

			{#if guided}
				<AgentGuidedSteps
					{m}
					agent={a}
					{canAct}
					nameOf={(id: string | null | undefined, fb?: string) => session.nameOf(id, fb)}
				/>
			{:else if agentState !== 'installed' && agentState !== 'installing'}
				<AgentInstallSection
					{m}
					agent={a}
					{agentState}
					{canAct}
					{why}
					isAdmin={session.isAdmin}
					{onmakeimage}
				/>
			{/if}

			{#if a.method !== 'guided' && (agentState === 'installed' || agentState === 'failed')}
				<hr class="rule" />
				<div class="stack g-12">
					<div class="row g-12">
						{@render action('Check status', 'btn-sec', () => void checkAgent(m))}
						<span class="sm muted action-desc">
							Reads the agent’s service state and version from the machine.
						</span>
					</div>
					{#if agentState === 'installed' && a.profile_id && a.profile_name}
						{@const pid = a.profile_id}
						{@const pname = a.profile_name}
						<div class="row g-12">
							{@render action('Reinstall', 'btn-sec', () => void installAgent(m, pid, pname))}
							<span class="sm muted action-desc">
								Reinstalls with the same profile; keeps the existing before-agent snapshot. Use when
								it stops reporting.
							</span>
						</div>
					{/if}
					<div class="row g-12">
						{@render action('Uninstall', 'btn-red', () => (uninstallOpen = true))}
						<span class="sm muted action-desc">The machine stops reporting to ControlUp.</span>
					</div>
				</div>
			{:else if agentState === 'not_installed' && !guided}
				<div class="row g-12">
					{@render action('Check status', 'btn-gh', () => void checkAgent(m))}
					<span class="xs muted action-desc">
						Installed it manually? Check status detects it.
					</span>
				</div>
			{/if}
		{/if}
	</section>

	<AgentLogsPanel {m} agent={a} {agentState} {why} />
</div>

<AgentDialogs {m} bind:restartOpen bind:uninstallOpen {onmakeimage} />

<style>
	.firstboot-note {
		margin: 0;
	}
	.facts {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
		gap: 14px 24px;
		font-size: 13px;
		margin: 0;
	}
	.facts dd {
		margin: 0;
		font-weight: 500;
		overflow-wrap: anywhere;
	}
	.action-desc {
		flex: 1 1 260px;
	}
</style>
