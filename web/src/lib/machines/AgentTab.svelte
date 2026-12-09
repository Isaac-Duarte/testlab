<script lang="ts">
	// The machine's ControlUp agent (WP-11): state, install with a profile (a "before-agent"
	// snapshot is taken first), check status, collect logs, uninstall. A guided profile
	// (ADR-0002 #13) shows the admin's steps as a checklist; ticking every step marks it installed.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import {
		agentProfilesQuery,
		checkAgent,
		collectAgentLogs,
		installAgent,
		machineAgentQuery,
		setGuidedStep,
		uninstallAgent
	} from '#lib/data/agent.svelte.js';
	import { rebootMachine } from '#lib/data/actions.js';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import {
		AGENT_JOB_KINDS,
		fileSize,
		logsBlurb,
		methodLabel,
		noStepsText,
		osName,
		usableProfiles
	} from '#lib/domain/agent.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import AgentBadge from './AgentBadge.svelte';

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
	const profiles = agentProfilesQuery();
	const a = $derived(agent.data);
	const agentState = $derived(a?.state ?? m.agent_state);
	let firstBoot = $state(false);
	const os = $derived(osName(m.os));

	// Refresh when an agent-related job on this machine changes state (started here, by the
	// create job, or by someone else), or when the machine's own agent state moves.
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

	// Install: pick a profile that works on this machine's system.
	const usable = $derived(usableProfiles(profiles.data, m.os));
	let pickedId = $state<string | null>(null);
	const profileId = $derived(
		pickedId ??
			usable.find((p) => p.id === (a?.profile_id ?? m.agent_profile_id))?.id ??
			usable[0]?.id ??
			''
	);
	const picked = $derived(usable.find((p) => p.id === profileId));
	const pickedMethod = $derived(picked?.methods[m.os]);

	// Guided checklist: the machine's own profile is guided.
	const guided = $derived(!!a && a.method === 'guided' && !!a.profile_id);
	const allDone = $derived(!!a && a.steps.length > 0 && a.steps.every((s) => s.done));
	let saving = $state(false);
	async function tick(i: number, done: boolean) {
		if (!a?.profile_id) return;
		saving = true;
		await setGuidedStep(m, a.profile_id, i, done);
		saving = false;
	}
	async function markAll() {
		if (!a?.profile_id) return;
		saving = true;
		await setGuidedStep(m, a.profile_id, 'all');
		saving = false;
	}
	/** Members don't get a profile's steps from the list; attaching the profile fetches them. */
	async function startGuided() {
		if (!picked) return;
		saving = true;
		await setGuidedStep(m, picked.id, 0, false);
		saving = false;
	}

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
	<section class="card pad grow stack" style="gap:18px" aria-labelledby="agent-tab-t">
		<div
			style="display:flex;justify-content:space-between;gap:12px;align-items:center;flex-wrap:wrap"
		>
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
				<div class="note info" role="status" style="margin:0">
					<Icon name="info" />
					<div class="stack" style="gap:8px;min-width:0">
						<span>
							<strong>Installed. Starts on the next restart.</strong> It registers with ControlUp
							when this machine{onmakeimage ? ', or each machine made from its base image,' : ''} next
							boots.{onmakeimage ? ' For a base image, make it before restarting.' : ''}
						</span>
						<div class="row" style="gap:8px">
							{#if onmakeimage}<button type="button" class="btn btn-sec" onclick={onmakeimage}>
									Make base image…
								</button>{/if}
							{@render action('Restart now…', 'btn-gh', () => (restartOpen = true))}
						</div>
					</div>
				</div>
			{:else if a.message}
				<p
					class="sm {agentState === 'failed' ? '' : 'muted'}"
					style={agentState === 'failed' ? 'color:var(--status-error-text)' : ''}
					role="status"
				>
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
				<hr class="rule" />
				{#if a.steps.length === 0}
					<div class="note warn"><Icon name="warning" /><span>{noStepsText()}</span></div>
				{:else}
					<fieldset
						class="stack"
						style="gap:12px;border:1px solid var(--border);border-radius:10px;padding:14px 16px;margin:0"
						disabled={!canAct || saving}
					>
						<legend class="label" style="padding:0 6px">
							Do these inside the machine and tick each one
						</legend>
						{#each a.steps as s, i (i)}
							<label class="check" for="gstep-{i}">
								<input
									id="gstep-{i}"
									type="checkbox"
									checked={s.done}
									onchange={(e) => void tick(i, e.currentTarget.checked)}
								/>
								<span class="stack" style="gap:2px;min-width:0">
									<span class="xs muted">
										Step {i + 1} of {a.steps.length}{#if s.done && (s.done_by || s.done_at)}: done{s.done_by
												? ` by ${session.nameOf(s.done_by, s.done_by)}`
												: ''}{s.done_at ? `, ${dateTime(s.done_at)}` : ''}{/if}
									</span>
									<Markdown text={s.text} />
								</span>
							</label>
						{/each}
					</fieldset>
					<div class="row" style="gap:12px">
						{#if allDone}
							<p class="sm" role="status">
								<Icon name="check" size={14} /> All steps done. Agent marked as installed.
							</p>
						{:else}
							<button
								type="button"
								class="btn btn-sec"
								disabled={!canAct || saving}
								onclick={markAll}
							>
								Mark all done
							</button>
							<span class="xs muted" style="flex:1 1 240px">
								The agent is marked installed when every step is ticked.{canAct
									? ''
									: ' Only the owner and admins can tick them on an unshared machine.'}
							</span>
						{/if}
					</div>
				{/if}
			{:else if agentState !== 'installed' && agentState !== 'installing'}
				<hr class="rule" />
				{#if profiles.isPending}
					<Skeleton h="60px" />
				{:else if usable.length === 0}
					<p class="sm muted">
						No agent profile supports {os} yet. An admin can add one under
						<a href="/agents">Agent profiles</a>.
					</p>
				{:else}
					<div class="field" style="max-width:420px">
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
								Takes a <b class="mono" style="font-weight:600">before-agent</b> snapshot first, then
								installs. About a minute; the machine keeps running.
							</span>
						</div>
						{#if m.os === 'windows'}
							<fieldset class="stack base-image" disabled={!canAct}>
								<legend class="label">For a base image</legend>
								<label class="check" for="ag-firstboot">
									<input id="ag-firstboot" type="checkbox" bind:checked={firstBoot} />
									<span>
										<span class="label">Start on first boot</span>
										<span class="help" style="display:block;margin-top:2px">
											Installs without registering. Each machine made from this one’s base image
											registers as its own device on its first boot (ONLYSTARTONBOOT=1). Then make
											the base image while this machine runs, without restarting it.
										</span>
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
							{@render action(
								agentState === 'failed' ? 'Try installing again' : 'Install agent',
								'btn-pri',
								() => void installAgent(m, picked.id, picked.name, m.os === 'windows' && firstBoot)
							)}
						</div>
					{:else if pickedMethod?.method === 'guided' && picked}
						<p class="sm muted">
							This profile uses guided steps: install the agent inside the machine and tick each
							step here.
						</p>
						{#if session.isAdmin && pickedMethod.steps.length === 0}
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
			{/if}

			{#if a.method !== 'guided' && (agentState === 'installed' || agentState === 'failed')}
				<hr class="rule" />
				<div class="stack" style="gap:12px">
					<div class="row" style="gap:12px">
						{@render action('Check status', 'btn-sec', () => void checkAgent(m))}
						<span class="sm muted" style="flex:1 1 260px">
							Reads the agent’s service state and version from the machine.
						</span>
					</div>
					{#if agentState === 'installed' && a.profile_id && a.profile_name}
						{@const pid = a.profile_id}
						{@const pname = a.profile_name}
						<div class="row" style="gap:12px">
							{@render action('Reinstall', 'btn-sec', () => void installAgent(m, pid, pname))}
							<span class="sm muted" style="flex:1 1 260px">
								Reinstalls with the same profile; keeps the existing before-agent snapshot. Use when
								it stops reporting.
							</span>
						</div>
					{/if}
					<div class="row" style="gap:12px">
						{@render action('Uninstall', 'btn-red', () => (uninstallOpen = true))}
						<span class="sm muted" style="flex:1 1 260px">
							The machine stops reporting to ControlUp.
						</span>
					</div>
				</div>
			{:else if agentState === 'not_installed' && !guided}
				<div class="row" style="gap:12px">
					{@render action('Check status', 'btn-gh', () => void checkAgent(m))}
					<span class="xs muted" style="flex:1 1 260px">
						Installed it manually? Check status detects it.
					</span>
				</div>
			{/if}
		{/if}
	</section>

	<aside class="card pad side-col stack" style="gap:12px" aria-labelledby="logs-t">
		<h2 id="logs-t" class="sec-title">Agent logs</h2>
		<p class="sm muted">{logsBlurb(m.os)}</p>
		{#if a?.logs}
			<div class="stack" style="gap:4px;padding:12px;border-radius:10px;background:var(--muted)">
				<a class="row" href={a.logs.download_url} download style="font-weight:600">
					<Icon name="download" size={16} />Download the newest logs
				</a>
				<span class="xs muted" title={utcTitle(a.logs.created_at)}>
					{fileSize(a.logs.size_bytes)} zip, collected {dateTime(a.logs.created_at)}
				</span>
			</div>
		{:else if a}
			<p class="xs muted">No logs collected yet.</p>
		{/if}
		<div>
			{@render action(
				'Collect logs',
				'btn-sec',
				() => void collectAgentLogs(m),
				agentState === 'not_installed'
			)}
		</div>
	</aside>
</div>

<Dialog
	bind:open={restartOpen}
	alert
	title="Restart {m.name} now?"
	description="Restarting starts the agent, which registers this machine with ControlUp as a device.{onmakeimage
		? ' Want a base image whose machines each register on their own? Make it first, without restarting.'
		: ''}"
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (restartOpen = false)}>Cancel</button>
		{#if onmakeimage}
			<button
				type="button"
				class="btn btn-sec"
				onclick={() => {
					restartOpen = false;
					onmakeimage?.();
				}}
			>
				Make base image…
			</button>
		{/if}
		<button
			type="button"
			class="btn btn-pri"
			onclick={() => {
				restartOpen = false;
				void rebootMachine(m);
			}}
		>
			Restart and register
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={uninstallOpen}
	alert
	title="Remove the agent from {m.name}?"
	description="The machine stops reporting to ControlUp. You can reinstall it from this tab."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (uninstallOpen = false)}>
			Keep the agent
		</button>
		<button
			type="button"
			class="btn btn-des"
			onclick={() => {
				uninstallOpen = false;
				void uninstallAgent(m);
			}}
		>
			Uninstall
		</button>
	{/snippet}
</Dialog>

<style>
	.facts {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
		gap: 14px 24px;
		font-size: 13px;
		margin: 0;
	}
	.base-image {
		gap: 8px;
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
		margin: 0;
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
	.facts dd {
		margin: 0;
		font-weight: 500;
		overflow-wrap: anywhere;
	}
</style>
