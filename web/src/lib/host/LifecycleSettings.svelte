<script lang="ts">
	// Team page (admins): automatic deletion of expired machines and idle hibernation / auto-stop
	// (GET/PATCH /api/host/lifecycle). Only machines Testlab created are ever touched.
	import { api } from '#lib/api/client.js';
	import type { IdleAction } from '#lib/api/types/IdleAction.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { lifecycleQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const q = lifecycleQuery();
	const s = $derived(q.data);

	let editing = $state(false);
	let expiry = $state(true);
	let hours = $state(4);
	let idleAction = $state<IdleAction>('hibernate');
	let saving = $state(false);
	const problem = $derived(
		!Number.isInteger(hours) || hours < 0 || hours > 720 ? 'Enter whole hours from 0 to 720.' : ''
	);

	async function save() {
		if (problem) return;
		saving = true;
		const r = await attempt(
			() =>
				api.updateLifecycle({
					expiry_enabled: expiry,
					idle_stop_hours: hours,
					idle_action: idleAction
				}),
			'Couldn’t change automatic cleanup',
			() => void save()
		);
		saving = false;
		if (r) {
			editing = false;
			queryClient.setQueryData(keys.lifecycle, r);
			toasts.success('Automatic cleanup saved');
			void refresh(['audit']);
		}
	}
</script>

<section class="card pad stack" style="gap:12px" aria-labelledby="cleanup-t">
	<div>
		<h2 id="cleanup-t" class="sec-title">Automatic cleanup</h2>
		<p class="sm muted" style="margin-top:2px">
			Frees RAM and disk. Only machines created in Testlab are affected; every action is in the
			audit log. <LearnMore page="cleanup" about="automatic cleanup" />
		</p>
	</div>
	{#if s && editing}
		<form
			class="stack"
			style="gap:14px"
			onsubmit={(e) => {
				e.preventDefault();
				void save();
			}}
		>
			<label class="check">
				<input type="checkbox" bind:checked={expiry} />
				<span>
					<span class="label">Delete machines when their date passes</span><span
						class="help"
						style="display:block;margin-top:2px"
					>
						Owners are warned a day before and can change or clear the date.
					</span>
				</span>
			</label>
			<div class="field" style="gap:4px">
				<label class="label" for="idle-hours">
					{idleAction === 'hibernate' ? 'Hibernate' : 'Stop'} idle machines after (hours)
				</label>
				<input
					id="idle-hours"
					class="input num sm"
					type="number"
					min="0"
					max="720"
					step="1"
					style="max-width:120px"
					bind:value={hours}
					aria-invalid={!!problem}
					aria-describedby="idle-help"
				/>
				<span id="idle-help" class="xs {problem ? 'err-text' : 'muted'}">
					{problem ||
						'Idle: no open console, no job and no action on it. 0 = never. Keep running on a machine opts it out.'}
				</span>
			</div>
			<div class="field" style="gap:4px">
				<label class="label" for="idle-action">Idle action</label>
				<select
					id="idle-action"
					class="input sm"
					style="max-width:260px"
					bind:value={idleAction}
					disabled={hours === 0}
					aria-describedby="idle-action-help"
				>
					<option value="hibernate">Hibernate (save memory to disk)</option>
					<option value="stop">Stop (shut down)</option>
				</select>
				<span id="idle-action-help" class="xs muted">
					Hibernate frees RAM, keeps open sessions, and syncs the guest clock on resume. Falls back
					to stop on unsupported nodes or low disk space.
				</span>
			</div>
			<div class="row" style="gap:8px">
				<button type="submit" class="btn btn-pri btn-sm" disabled={saving || !!problem}>
					{saving ? 'Saving…' : 'Save'}
				</button>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
					Cancel
				</button>
			</div>
		</form>
	{:else if s}
		<div class="row sm" style="gap:8px 16px;justify-content:space-between">
			<dl class="stack" style="gap:4px;margin:0">
				<div class="row" style="gap:6px">
					<dt class="muted">Expired machines:</dt>
					<dd style="margin:0">
						{s.expiry_enabled ? 'deleted' : 'kept (automatic deletion is off)'}
					</dd>
				</div>
				<div class="row" style="gap:6px">
					<dt class="muted">Idle machines:</dt>
					<dd style="margin:0">
						{s.idle_stop_hours
							? `${s.idle_action === 'hibernate' ? 'hibernated' : 'stopped'} after ${s.idle_stop_hours} h`
							: 'never hibernated or stopped'}
					</dd>
				</div>
			</dl>
			<button
				type="button"
				class="btn btn-gh btn-sm"
				onclick={() => {
					expiry = s.expiry_enabled;
					hours = s.idle_stop_hours;
					idleAction = s.idle_action;
					editing = true;
				}}
			>
				Change
			</button>
		</div>
	{:else if q.isPending}
		<div class="stack" style="gap:8px" aria-busy="true">
			<Skeleton w="50%" /><Skeleton w="40%" />
		</div>
	{:else}
		<ErrorNote
			error={q.error}
			context="Couldn’t load the cleanup settings"
			onretry={() => q.refetch()}
		/>
	{/if}
</section>
