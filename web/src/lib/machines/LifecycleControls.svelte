<script lang="ts">
	// Machine page (owner and admins): when it deletes itself, and Keep running (never
	// hibernated or stopped for being idle).
	import { api } from '#lib/api/client.js';
	import type { LifecycleSettings } from '#lib/api/types/LifecycleSettings.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { attempt } from '#lib/data/actions.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { dateOnly, plural } from '#lib/domain/format.js';
	import { EXPIRY_CHOICES } from '#lib/domain/lifecycle.js';

	let { m, settings }: { m: Machine; settings: LifecycleSettings | undefined } = $props();

	let editing = $state(false);
	let choice = $state('7');
	let saving = $state(false);
	let keepRunningBusy = $state(false);

	async function saveExpiry() {
		saving = true;
		const days = choice === 'never' ? null : Number(choice);
		const r = await attempt(
			() => api.setExpiry(m.id, days),
			`Couldn’t change when ${m.name} deletes itself`,
			() => void saveExpiry()
		);
		saving = false;
		if (r) {
			editing = false;
			queryClient.setQueryData(keys.machine(m.id), r);
			toasts.success(
				r.expires_at
					? `${m.name} deletes itself on ${dateOnly(r.expires_at)}`
					: `${m.name} no longer deletes itself`
			);
		}
	}

	async function setKeepRunning(e: Event & { currentTarget: HTMLInputElement }) {
		const el = e.currentTarget;
		const on = el.checked;
		keepRunningBusy = true;
		const r = await attempt(
			() => api.setKeepRunning(m.id, on),
			`Couldn’t change Keep running for ${m.name}`
		);
		keepRunningBusy = false;
		if (r) {
			queryClient.setQueryData(keys.machine(m.id), r);
			const idleVerb = settings?.idle_action === 'stop' ? 'stops' : 'hibernates';
			toasts.success(on ? `${m.name} keeps running when idle` : `${m.name} ${idleVerb} when idle`);
		} else {
			el.checked = m.keep_running;
		}
	}

	const idleHelp = $derived(
		settings?.idle_stop_hours === 0
			? 'Idle machines aren’t stopped or hibernated on this host right now.'
			: `Don’t ${settings?.idle_action === 'stop' ? 'stop' : 'hibernate'} it after ${settings?.idle_stop_hours ?? 4} h without use. For long-running tests.`
	);
</script>

<div class="stack" style="gap:14px;padding-top:12px;border-top:1px solid var(--border)">
	<label class="check">
		<input
			type="checkbox"
			checked={m.keep_running}
			disabled={keepRunningBusy}
			onchange={(e) => void setKeepRunning(e)}
		/>
		<span>
			<span class="label">Keep running</span><span
				class="help"
				style="display:block;margin-top:2px"
			>
				{idleHelp}
			</span>
		</span>
	</label>

	{#if editing}
		<form
			class="stack"
			style="gap:8px"
			onsubmit={(e) => {
				e.preventDefault();
				void saveExpiry();
			}}
		>
			<label class="label" for="expiry-{m.id}">Delete it automatically</label>
			<select id="expiry-{m.id}" class="input sm" bind:value={choice}>
				{#each EXPIRY_CHOICES as d (d)}<option value={String(d)}>
						In {plural(d, 'day')}
					</option>{/each}
				<option value="never">Never</option>
			</select>
			<div class="row" style="gap:8px">
				<button type="submit" class="btn btn-pri btn-sm" disabled={saving}>
					{saving ? 'Saving…' : 'Save'}
				</button>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
					Cancel
				</button>
			</div>
		</form>
	{:else}
		<div>
			<button
				type="button"
				class="btn btn-sec btn-sm"
				onclick={() => {
					choice = '7';
					editing = true;
				}}
			>
				{m.expires_at ? 'Change deletion date' : 'Set a deletion date'}
			</button>
		</div>
	{/if}
</div>
