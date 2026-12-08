<script lang="ts">
	// The machine's ControlUp agent. labd can't install, reinstall or collect logs yet, so the
	// actions are disabled with "Coming in a later release" and profiles are sample data.
	// A guided install (ADR-0002 #13) shows the admin's steps as a checklist to tick off.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { kindOf } from '#lib/domain/catalog.js';
	import {
		AGENT_ACTIONS_AVAILABLE,
		AGENT_LATER,
		NO_GUIDED_STEPS,
		SAMPLE_PROFILES,
		agentSupport,
		methodFor
	} from '#lib/stubs/agent.js';
	import ComingSoon from '#lib/ui/ComingSoon.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let { m, canAct }: { m: Machine; canAct: boolean } = $props();

	const support = $derived(agentSupport(kindOf(m.os, m.gpu)));
	let profileId = $state(SAMPLE_PROFILES[0].id);
	const profile = $derived(SAMPLE_PROFILES.find((p) => p.id === profileId) ?? SAMPLE_PROFILES[0]);
	const method = $derived(methodFor(profile, m.os));
	let ticked = $state<boolean[]>([]);
	$effect(() => {
		ticked = method.kind === 'guided' ? method.steps.map(() => false) : [];
	});
	const allTicked = $derived(ticked.length > 0 && ticked.every(Boolean));
	const osName = $derived({ windows: 'Windows', linux: 'Linux', chrome_os: 'ChromeOS', mac_os: 'macOS' }[m.os]);
</script>

<div class="stack" style="gap:16px">
	<ComingSoon what="Installing the agent from Testlab" />
	<div class="split">
		<section class="card pad grow stack" style="gap:18px" aria-labelledby="agent-tab-t">
			<div style="display:flex;justify-content:space-between;gap:12px;align-items:center;flex-wrap:wrap">
				<h2 id="agent-tab-t" class="sec-title">ControlUp agent</h2>
				{#if m.agent_installed}
					<span class="badge s-run"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="4" fill="currentColor" /></svg>Installed</span>
				{:else}
					<span class="badge s-stop"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="currentColor" /></svg>Not installed</span>
				{/if}
			</div>

			{#if m.agent_installed}
				<p class="sm muted">The agent is on this machine and reports to ControlUp.</p>
				<hr class="rule" />
				<div class="stack" style="gap:12px">
					{#each [['Collect logs', 'Zips the agent’s log folders so you can download them or attach them to a ticket.', 'btn-sec'], ['Reinstall', 'Removes and installs the agent again with the same profile. Try this when it stops reporting.', 'btn-sec'], ['Uninstall', 'Takes the agent off. The machine stops reporting to its tenant.', 'btn-red']] as [label, help, cls] (label)}
						<div class="row" style="gap:12px">
							<Tip text={AGENT_LATER}><button type="button" class="btn {cls}" disabled>{label}</button></Tip>
							<span class="sm muted" style="flex:1 1 260px">{help}</span>
						</div>
					{/each}
				</div>
			{:else if support === 'none'}
				<p class="sm muted">There’s no ControlUp agent installer for {osName} in Testlab yet. An admin needs to add one under Agent profiles.</p>
			{:else}
				<p class="sm muted">
					{m.state === 'running' ? 'It isn’t reporting to ControlUp.' : 'Start the machine to install it.'} Pick the profile that says which tenant it should report to.
				</p>
				<div class="field" style="max-width:420px">
					<label class="label" for="ag-prof">Agent profile <span class="opt">(sample)</span></label>
					<select id="ag-prof" class="input" bind:value={profileId} disabled={!canAct}>
						{#each SAMPLE_PROFILES as p (p.id)}<option value={p.id}>{p.name} ({p.tenant})</option>{/each}
					</select>
				</div>

				{#if method.kind === 'automatic'}
					<div class="row" style="gap:12px">
						<Tip text={AGENT_LATER}><button type="button" class="btn btn-pri" disabled={!AGENT_ACTIONS_AVAILABLE || !canAct}>Install agent</button></Tip>
						<span class="sm muted">Testlab copies <span class="mono">{method.installer}</span> in and runs it silently. About 1 min; the machine keeps running.</span>
					</div>
				{:else if method.kind === 'guided'}
					{#if method.steps.length === 0}
						<div class="note warn"><Icon name="warning" /><span>{m.os === 'chrome_os' ? NO_GUIDED_STEPS.chrome_os : NO_GUIDED_STEPS.other} Ask an admin to add them under Agent profiles.</span></div>
					{:else}
						<fieldset class="stack" style="gap:10px;border:1px solid var(--border);border-radius:10px;padding:14px 16px;margin:0">
							<legend class="label" style="padding:0 6px">Do these inside the machine, then tick each one</legend>
							{#each method.steps as step, i (i)}
								<label class="check" for="gstep-{i}">
									<input id="gstep-{i}" type="checkbox" bind:checked={ticked[i]} disabled={!canAct} />
									<span><span class="xs muted">Step {i + 1} of {method.steps.length}</span><span style="display:block">{step}</span></span>
								</label>
							{/each}
						</fieldset>
						{#if allTicked}
							<p class="sm" role="status"><Icon name="check" size={14} /> All steps done. Recording it as installed is {AGENT_LATER.toLowerCase()}.</p>
						{:else}
							<p class="xs muted">When every step is ticked, Testlab records the agent as installed.</p>
						{/if}
					{/if}
				{:else}
					<p class="sm muted">This profile has no installer for {osName} yet.</p>
				{/if}
			{/if}
		</section>
		<aside class="card pad side-col stack" style="gap:12px" aria-labelledby="logs-t">
			<h2 id="logs-t" class="sec-title">Log collections</h2>
			<p class="sm muted">Zipped agent logs you collected show here, ready to download. Collecting logs is {AGENT_LATER.toLowerCase()}.</p>
		</aside>
	</div>
</div>
