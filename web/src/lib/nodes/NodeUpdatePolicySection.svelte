<script lang="ts">
	// Global fleet worker node update policy card (`PATCH /api/nodes/update-policy`).
	import { untrack } from 'svelte';
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeUpdateDrainMode } from '#lib/api/types/NodeUpdateDrainMode.js';
	import type { NodeUpdatePolicy } from '#lib/api/types/NodeUpdatePolicy.js';
	import type { NodeUpdatePolicyMode } from '#lib/api/types/NodeUpdatePolicyMode.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	let { policy }: { policy: NodeUpdatePolicy } = $props();

	const MODE_OPTIONS: { value: NodeUpdatePolicyMode; label: string }[] = [
		{ value: 'manual', label: 'Manual' },
		{ value: 'auto', label: 'Automatic' }
	];

	const WEEKDAYS: readonly { day: number; label: string; full: string }[] = [
		{ day: 0, label: 'Sun', full: 'Sunday' },
		{ day: 1, label: 'Mon', full: 'Monday' },
		{ day: 2, label: 'Tue', full: 'Tuesday' },
		{ day: 3, label: 'Wed', full: 'Wednesday' },
		{ day: 4, label: 'Thu', full: 'Thursday' },
		{ day: 5, label: 'Fri', full: 'Friday' },
		{ day: 6, label: 'Sat', full: 'Saturday' }
	];

	const HOURS = Array.from({ length: 24 }, (_, i) => i);

	let mode = $state<NodeUpdatePolicyMode>('manual');
	let drainMode = $state<NodeUpdateDrainMode>('auto');
	let maxConcurrent = $state(1);
	let drainTimeoutMin = $state(15);
	let pauseOnFailure = $state(true);
	let autoCordon = $state(true);
	let mwEnabled = $state(false);
	let mwDays = $state<number[]>([]);
	let mwStartHour = $state(2);
	let mwDuration = $state(4);
	let dirty = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);

	function seedFrom(p: NodeUpdatePolicy) {
		mode = p.mode;
		drainMode = p.drain_mode;
		maxConcurrent = p.max_concurrent;
		drainTimeoutMin = Math.max(1, Math.round(p.drain_timeout_secs / 60));
		pauseOnFailure = p.pause_on_failure;
		autoCordon = p.auto_cordon;
		mwEnabled = p.maintenance_window?.enabled ?? false;
		mwDays = [...(p.maintenance_window?.days ?? [])];
		mwStartHour = p.maintenance_window?.start_hour_utc ?? 2;
		mwDuration = p.maintenance_window?.duration_hours ?? 4;
		dirty = false;
		error = null;
	}

	let seededOnce = false;
	$effect(() => {
		const p = policy;
		if (!seededOnce || !untrack(() => dirty)) {
			untrack(() => seedFrom(p));
			seededOnce = true;
		}
	});

	function toggleDay(day: number) {
		dirty = true;
		if (mwDays.includes(day)) {
			mwDays = mwDays.filter((d) => d !== day);
		} else {
			mwDays = [...mwDays, day].sort((a, b) => a - b);
		}
	}

	function formatHour(h: number): string {
		return `${String(h).padStart(2, '0')}:00 UTC`;
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		busy = true;
		error = null;
		const clampedConcurrent = Math.min(10, Math.max(1, Math.round(maxConcurrent)));
		const clampedTimeoutSecs = Math.min(7200, Math.max(60, Math.round(drainTimeoutMin) * 60));
		const clampedDuration = Math.min(24, Math.max(1, Math.round(mwDuration)));
		try {
			const saved = await nodesApi.updateNodeUpdatePolicy({
				mode,
				drain_mode: drainMode,
				max_concurrent: clampedConcurrent,
				drain_timeout_secs: clampedTimeoutSecs,
				pause_on_failure: pauseOnFailure,
				auto_cordon: autoCordon,
				maintenance_window: {
					enabled: mwEnabled,
					days: mwDays,
					start_hour_utc: mwStartHour,
					duration_hours: clampedDuration
				}
			});
			seedFrom(saved);
			toasts.success('Update policy saved');
			void refresh(keys.nodeUpdatePolicy);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<section class="card pad stack g-16" aria-labelledby="policy-title">
	<div>
		<h2 id="policy-title" class="sec-title">Update policy</h2>
		<p class="sm muted" style="margin-top:2px">
			Controls how compute nodes roll forward to match the controller version. Per-node overrides
			live in each node’s settings.
		</p>
	</div>

	<form class="stack g-16" onsubmit={submit}>
		<div class="field">
			<span class="label">Fleet mode</span>
			<div class="self-start">
				<Segmented
					bind:value={mode}
					options={MODE_OPTIONS}
					label="Fleet update mode"
					onchange={() => (dirty = true)}
				/>
			</div>
			<span class="help">
				{mode === 'auto'
					? 'Outdated nodes update automatically in rolling batches.'
					: 'Nodes update only when an admin starts an update or rollout.'}
			</span>
		</div>

		<div class="policy-grid">
			<div class="field">
				<label class="label" for="pol-drain">Default drain behavior</label>
				<select id="pol-drain" class="input" bind:value={drainMode} onchange={() => (dirty = true)}>
					<option value="auto">Automatic (quiesce KVM, wait idle Tart)</option>
					<option value="quiesce">Quiesce connections (KVM only)</option>
					<option value="wait_idle">Wait until idle (0 running VMs)</option>
					<option value="hibernate_vms">Hibernate VMs and resume after</option>
					<option value="stop_vms">Stop running VMs</option>
				</select>
			</div>

			<div class="field">
				<label class="label" for="pol-conc">Max concurrent nodes</label>
				<input
					id="pol-conc"
					class="input num"
					type="number"
					min="1"
					max="10"
					step="1"
					bind:value={maxConcurrent}
					oninput={() => (dirty = true)}
				/>
				<span class="help">1–10 nodes updated at once.</span>
			</div>

			<div class="field">
				<label class="label" for="pol-timeout">Drain timeout (minutes)</label>
				<input
					id="pol-timeout"
					class="input num"
					type="number"
					min="1"
					max="120"
					step="1"
					bind:value={drainTimeoutMin}
					oninput={() => (dirty = true)}
				/>
				<span class="help">Aborts cleanly if workloads or consoles stay open.</span>
			</div>
		</div>

		<div class="stack g-10">
			<label class="check">
				<input type="checkbox" bind:checked={pauseOnFailure} onchange={() => (dirty = true)} />
				<span>
					<span class="label">Pause rollout on failure</span>
					<span class="help">
						Halt remaining nodes immediately if any node fails verification or rolls back.
					</span>
				</span>
			</label>

			<label class="check">
				<input type="checkbox" bind:checked={autoCordon} onchange={() => (dirty = true)} />
				<span>
					<span class="label">Cordon nodes during update</span>
					<span class="help">
						Block new placements while draining and restore the node’s prior state afterward.
					</span>
				</span>
			</label>
		</div>

		<div class="divider-top stack g-12">
			<label class="check">
				<input type="checkbox" bind:checked={mwEnabled} onchange={() => (dirty = true)} />
				<span>
					<span class="label">Maintenance window (UTC)</span>
					<span class="help">
						Gate automatic rollouts to a recurring UTC window. Manual updates bypass this window.
					</span>
				</span>
			</label>

			{#if mwEnabled}
				<div class="mw-panel stack g-12 tray-in">
					<div class="field">
						<span class="label">Allowed days (UTC)</span>
						<div class="row g-6" role="group" aria-label="Allowed UTC weekdays">
							{#each WEEKDAYS as d (d.day)}
								<button
									type="button"
									class="btn btn-sm day-btn {mwDays.includes(d.day)
										? 'btn-sec active-day'
										: 'btn-gh'}"
									aria-pressed={mwDays.includes(d.day)}
									aria-label={d.full}
									onclick={() => toggleDay(d.day)}
								>
									{d.label}
								</button>
							{/each}
						</div>
						<span class="help">
							{mwDays.length === 0 ? 'Every day of the week.' : 'Selected UTC weekdays only.'}
						</span>
					</div>

					<div class="mw-grid">
						<div class="field">
							<label class="label" for="pol-mw-start">Start hour (UTC)</label>
							<select
								id="pol-mw-start"
								class="input num"
								bind:value={mwStartHour}
								onchange={() => (dirty = true)}
							>
								{#each HOURS as h (h)}
									<option value={h}>{formatHour(h)}</option>
								{/each}
							</select>
						</div>
						<div class="field">
							<label class="label" for="pol-mw-dur">Duration (hours)</label>
							<input
								id="pol-mw-dur"
								class="input num"
								type="number"
								min="1"
								max="24"
								step="1"
								bind:value={mwDuration}
								oninput={() => (dirty = true)}
							/>
						</div>
					</div>
				</div>
			{/if}
		</div>

		{#if error}
			<ErrorNote {error} context="Couldn’t save update policy" />
		{/if}

		<div class="row g-8">
			<button type="submit" class="btn btn-pri" disabled={busy || !dirty}>
				{busy ? 'Saving…' : 'Save policy'}
			</button>
			{#if dirty}
				<button type="button" class="btn btn-gh" disabled={busy} onclick={() => seedFrom(policy)}>
					Reset
				</button>
			{/if}
		</div>
	</form>
</section>

<style>
	.policy-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(210px, 100%), 1fr));
		gap: 14px;
	}
	.mw-panel {
		padding: 14px;
		border-radius: var(--radius-md);
		background: var(--muted);
		border: 1px solid var(--border);
	}
	.mw-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(180px, 100%), 1fr));
		gap: 12px;
	}
	.day-btn {
		border: 1px solid var(--border);
		min-width: 44px;
	}
	.day-btn.active-day {
		border-color: var(--foreground);
		font-weight: 600;
	}
</style>
