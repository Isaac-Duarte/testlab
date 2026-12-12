<script lang="ts">
	// Confirmation and parameter prompt dialog for a pack Day-2 action.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { runMachinePackAction } from '#lib/data/pack-actions.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import { asText, visibleParams, type PackActionTarget } from './param-helpers.js';

	let {
		target = $bindable<PackActionTarget | null>(null),
		m
	}: {
		target?: PackActionTarget | null;
		m: Machine;
	} = $props();

	let params = $state<Record<string, unknown>>({});

	$effect(() => {
		if (!target) {
			params = {};
			return;
		}
		const defaults: Record<string, unknown> = {};
		for (const p of target.action.params ?? []) {
			if (p.default !== undefined) defaults[p.key] = p.default;
		}
		params = defaults;
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		const current = target;
		if (!current) return;
		const submittedParams = { ...params };
		target = null;
		await runMachinePackAction(
			m,
			current.pack.pack_id,
			current.action.slug,
			current.action.label,
			submittedParams
		);
	}
</script>

<Dialog
	bind:open={
		() => !!target,
		(v) => {
			if (!v) target = null;
		}
	}
	title={target ? `${target.action.label}` : 'Run action'}
	description={target?.action.description ||
		`Run this action for ${target?.pack.pack_name} on ${m.name}.`}
>
	{#if target}
		<form id="pack-action-form" class="stack g-12" onsubmit={submit}>
			{#each visibleParams(target.action.params, m.os) as p (p.key)}
				<div class="field">
					<label class="label" for="actp-{p.key}">{p.label}</label>
					<input
						id="actp-{p.key}"
						class="input sm mono"
						required={p.required}
						value={asText(params[p.key])}
						oninput={(e) => (params = { ...params, [p.key]: e.currentTarget.value })}
					/>
				</div>
			{/each}
		</form>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (target = null)}>Cancel</button>
		<button type="submit" form="pack-action-form" class="btn btn-pri">Run action</button>
	{/snippet}
</Dialog>
