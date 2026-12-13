<script lang="ts">
	// Confirmation and rich typed parameter prompt dialog for Day-2 actions that require
	// explicit confirmation (`confirm: true`) or have more than 3 parameters.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { runMachinePackAction } from '#lib/data/pack-actions.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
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
	alert={Boolean(target?.action.confirm && visibleParams(target.action.params, m.os).length === 0)}
	title={target ? target.action.label : 'Run action'}
	description={target?.action.description ||
		`Run this action for ${target?.pack.pack_name} on ${m.name}.`}
>
	{#if target}
		<form id="pack-action-form" class="stack g-12" onsubmit={submit}>
			{#each visibleParams(target.action.params, m.os) as p (p.key)}
				<div class="field">
					<label class="label" for="actp-{p.key}">
						{p.label}{#if p.required}<span class="xs err-text"> *</span>{/if}
					</label>
					{#if p.kind === 'bool'}
						<label class="check">
							<input
								id="actp-{p.key}"
								type="checkbox"
								checked={Boolean(params[p.key] ?? p.default)}
								onchange={(e) => (params = { ...params, [p.key]: e.currentTarget.checked })}
							/>
							<span class="sm">Enabled</span>
						</label>
					{:else if p.kind === 'enum' && p.values}
						<select
							id="actp-{p.key}"
							class="input sm"
							required={p.required}
							value={asText(params[p.key] ?? p.default)}
							onchange={(e) => (params = { ...params, [p.key]: e.currentTarget.value })}
						>
							<option value="">Select…</option>
							{#each p.values as v (v)}<option value={v}>{v}</option>{/each}
						</select>
					{:else if p.kind === 'int'}
						<input
							id="actp-{p.key}"
							class="input sm num"
							type="number"
							step="1"
							required={p.required}
							value={params[p.key] !== undefined ? String(params[p.key]) : ''}
							oninput={(e) => {
								const raw = e.currentTarget.value;
								params = { ...params, [p.key]: raw === '' ? undefined : Number(raw) };
							}}
						/>
					{:else}
						<input
							id="actp-{p.key}"
							class="input sm mono"
							required={p.required}
							value={asText(params[p.key])}
							oninput={(e) => (params = { ...params, [p.key]: e.currentTarget.value })}
						/>
					{/if}
					{#if p.help_md}
						<Markdown text={p.help_md} class="xs muted" />
					{/if}
				</div>
			{/each}
		</form>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (target = null)}>Cancel</button>
		<button type="submit" form="pack-action-form" class="btn btn-pri">Run action</button>
	{/snippet}
</Dialog>
