<script lang="ts">
	// Right-hand Agent logs sidebar card on the machine's Agent tab: downloads the newest
	// collected log zip or triggers a fresh log collection job.
	import type { AgentState } from '#lib/api/types/AgentState.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineAgent } from '#lib/api/types/MachineAgent.js';
	import { collectAgentLogs } from '#lib/data/agent.svelte.js';
	import { fileSize, logsBlurb } from '#lib/domain/agent.js';
	import { dateTime, utcTitle } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let {
		m,
		agent,
		agentState,
		why
	}: {
		m: Machine;
		agent: MachineAgent | undefined;
		agentState: AgentState;
		why: string;
	} = $props();

	let collecting = $state(false);
	async function collect() {
		if (collecting) return;
		collecting = true;
		await collectAgentLogs(m);
		collecting = false;
	}
</script>

<aside class="card pad side-col stack g-12" aria-labelledby="logs-t">
	<h2 id="logs-t" class="sec-title">Agent logs</h2>
	<p class="sm muted">{logsBlurb(m.os)}</p>
	{#if agent?.logs}
		<div class="stack g-4 log-box">
			<a class="row semi" href={agent.logs.download_url} download>
				<Icon name="download" size={16} />Download the newest logs
			</a>
			<span class="xs muted" title={utcTitle(agent.logs.created_at)}>
				{fileSize(agent.logs.size_bytes)} zip, collected {dateTime(agent.logs.created_at)}
			</span>
		</div>
	{:else if agent}
		<p class="xs muted">No logs collected yet.</p>
	{/if}
	<div>
		{#if why}
			<Tip text={why}>
				<button type="button" class="btn btn-sec" disabled>Collect logs</button>
			</Tip>
		{:else if agentState === 'not_installed'}
			<Tip text="Install the agent first.">
				<button type="button" class="btn btn-sec" disabled>Collect logs</button>
			</Tip>
		{:else}
			<button
				type="button"
				class="btn btn-sec"
				disabled={collecting}
				onclick={() => void collect()}
			>
				{collecting ? 'Collecting…' : 'Collect logs'}
			</button>
		{/if}
	</div>
</aside>

<style>
	.log-box {
		padding: 12px;
		border-radius: 10px;
		background: var(--muted);
	}
</style>
