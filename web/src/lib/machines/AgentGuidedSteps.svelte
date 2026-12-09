<script lang="ts">
	// Guided agent install checklist on the machine's Agent tab: ticking every step marks
	// the agent installed.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineAgent } from '#lib/api/types/MachineAgent.js';
	import { setGuidedStep } from '#lib/data/agent.svelte.js';
	import { noStepsText } from '#lib/domain/agent.js';
	import { dateTime } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';

	let {
		m,
		agent,
		canAct,
		nameOf
	}: {
		m: Machine;
		agent: MachineAgent;
		canAct: boolean;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
	} = $props();

	let saving = $state(false);
	const allDone = $derived(agent.steps.length > 0 && agent.steps.every((s) => s.done));

	async function tick(i: number, done: boolean) {
		if (!agent.profile_id) return;
		saving = true;
		await setGuidedStep(m, agent.profile_id, i, done);
		saving = false;
	}

	async function markAll() {
		if (!agent.profile_id) return;
		saving = true;
		await setGuidedStep(m, agent.profile_id, 'all');
		saving = false;
	}
</script>

<hr class="rule" />
{#if agent.steps.length === 0}
	<div class="note warn"><Icon name="warning" /><span>{noStepsText()}</span></div>
{:else}
	<fieldset class="stack g-12 steps-box" disabled={!canAct || saving}>
		<legend class="label steps-legend">Do these inside the machine and tick each one</legend>
		{#each agent.steps as s, i (i)}
			<label class="check" for="gstep-{i}">
				<input
					id="gstep-{i}"
					type="checkbox"
					checked={s.done}
					onchange={(e) => void tick(i, e.currentTarget.checked)}
				/>
				<span class="stack step-body min-0">
					<span class="xs muted">
						Step {i + 1} of {agent.steps.length}{#if s.done && (s.done_by || s.done_at)}: done{s.done_by
								? ` by ${nameOf(s.done_by, s.done_by)}`
								: ''}{s.done_at ? `, ${dateTime(s.done_at)}` : ''}{/if}
					</span>
					<Markdown text={s.text} />
				</span>
			</label>
		{/each}
	</fieldset>
	<div class="row g-12">
		{#if allDone}
			<p class="sm" role="status">
				<Icon name="check" size={14} /> All steps done. Agent marked as installed.
			</p>
		{:else}
			<button type="button" class="btn btn-sec" disabled={!canAct || saving} onclick={markAll}>
				Mark all done
			</button>
			<span class="xs muted done-hint">
				The agent is marked installed when every step is ticked.{canAct
					? ''
					: ' Only the owner and admins can tick them on an unshared machine.'}
			</span>
		{/if}
	</div>
{/if}

<style>
	.steps-box {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 14px 16px;
		margin: 0;
	}
	.steps-legend {
		padding: 0 6px;
	}
	.step-body {
		gap: 2px;
	}
	.done-hint {
		flex: 1 1 240px;
	}
</style>
