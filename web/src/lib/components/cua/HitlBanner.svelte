<script lang="ts">
	// Live HITL takeover & resume banner. Gracefully renders nothing when there is no
	// active pending HITL approval or verifier lock so normal machine views stay unchanged.
	import { goto } from '$app/navigation';
	import type { HitlApproval, HitlMachineState } from '#lib/api/cua.js';
	import { toUiError } from '#lib/api/errors.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { machineHitlQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { ago, utcTitle } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import {
		activePendingApproval,
		hitlStatusLook,
		performHitlResume,
		performHitlTakeover
	} from './hitl.js';

	let {
		machineId,
		machineName = '',
		canAct = true,
		inConsole = false,
		initialState = undefined,
		actionSummary = undefined,
		ontakeover = undefined,
		onresolved = undefined
	}: {
		machineId: string;
		machineName?: string;
		canAct?: boolean;
		inConsole?: boolean;
		initialState?: HitlMachineState;
		actionSummary?: string;
		ontakeover?: (approval: HitlApproval) => void;
		onresolved?: (approval: HitlApproval) => void;
	} = $props();

	const hitlQuery = machineHitlQuery(
		() => machineId,
		() => initialState === undefined && !!machineId
	);

	const hitlState = $derived(initialState ?? hitlQuery.data);
	const approval = $derived(activePendingApproval(hitlState));
	const verifierLocked = $derived(!!hitlState?.verifier_locked && !approval);

	let takenOverId = $state<string | null>(null);
	let note = $state('');
	let busy = $state<'takeover' | 'approve' | 'deny' | null>(null);
	let inlineError = $state('');

	const takenOver = $derived(!!approval && takenOverId === approval.id);
	const statusLook = $derived(
		approval
			? hitlStatusLook(approval.status, takenOver)
			: { tone: 'busy' as const, shape: 'ring' as const, label: 'Verifying' }
	);

	// Reset local input state when switching machines or approval records.
	let lastApprovalId = '';
	$effect(() => {
		const nextId = approval?.id ?? '';
		if (nextId === lastApprovalId) return;
		lastApprovalId = nextId;
		note = '';
		inlineError = '';
		if (takenOverId && takenOverId !== nextId) takenOverId = null;
	});

	async function invalidateHitl() {
		await Promise.all([
			queryClient.invalidateQueries({ queryKey: keys.machineHitl(machineId) }),
			queryClient.invalidateQueries({ queryKey: keys.machine(machineId) }),
			queryClient.invalidateQueries({ queryKey: keys.audit(machineId) }),
			queryClient.invalidateQueries({ queryKey: keys.audit() })
		]);
	}

	async function handleTakeover() {
		if (!approval || busy) return;
		busy = 'takeover';
		inlineError = '';
		try {
			const updated = await performHitlTakeover(machineId, approval.id);
			takenOverId = updated.id;
			await invalidateHitl();
			if (ontakeover) {
				ontakeover(updated);
			} else if (!inConsole) {
				void goto(`/machines/${encodeURIComponent(machineId)}/console`);
			}
		} catch (err) {
			const e = toUiError(err, 'Couldn’t take over the console');
			inlineError = e.detail ? `${e.title}: ${e.detail}` : e.title;
			toasts.error(e.title, e.detail, e.hint);
		} finally {
			busy = null;
		}
	}

	async function handleResume(approved: boolean) {
		if (!approval || busy) return;
		busy = approved ? 'approve' : 'deny';
		inlineError = '';
		try {
			const updated = await performHitlResume(machineId, approval.id, approved, note);
			note = '';
			takenOverId = null;
			await invalidateHitl();
			toasts.success(
				approved ? 'Approved and resumed automation' : 'Denied and resumed automation',
				machineName ? `${machineName} can accept automated input again.` : undefined
			);
			onresolved?.(updated);
		} catch (err) {
			const e = toUiError(
				err,
				approved ? 'Couldn’t approve and resume' : 'Couldn’t deny and resume'
			);
			inlineError = e.detail ? `${e.title}: ${e.detail}` : e.title;
			toasts.error(e.title, e.detail, e.hint);
		} finally {
			busy = null;
		}
	}
</script>

{#if approval}
	<section
		class="card hitl-banner"
		class:console-mode={inConsole}
		aria-label="Human takeover request"
	>
		<div class="between hitl-top">
			<div class="row g-8 min-0">
				<StatusBadge look={statusLook} />
				<span class="semi hitl-title">
					{takenOver ? 'Human takeover active' : 'Automated input paused'}
				</span>
				<span class="xs muted nowrap" title={utcTitle(approval.created_at)}>
					{ago(approval.created_at, clock.now.getTime())}
				</span>
			</div>
			<span class="xs muted mono">#{approval.id.slice(0, 8)}</span>
		</div>

		<p class="sm wrap-any hitl-reason">{approval.reason}</p>

		{#if actionSummary}
			<p class="xs muted wrap-any hitl-summary">{actionSummary}</p>
		{/if}

		{#if inlineError}
			<p class="help err" role="alert">{inlineError}</p>
		{/if}

		{#if canAct}
			<div class="hitl-controls">
				<label class="sr-only" for="hitl-note-{approval.id}">Resolution note (optional)</label>
				<input
					id="hitl-note-{approval.id}"
					type="text"
					class="input sm hitl-note grow"
					placeholder="Optional note for the audit log…"
					disabled={busy !== null}
					bind:value={note}
				/>
				<div class="row g-8 hitl-actions">
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={busy !== null}
						onclick={() => void handleTakeover()}
					>
						<Icon name="desktop" size={14} />{busy === 'takeover'
							? 'Taking over…'
							: inConsole
								? 'Take over screen'
								: 'Take over'}
					</button>
					<button
						type="button"
						class="btn btn-red outlined btn-sm"
						disabled={busy !== null}
						onclick={() => void handleResume(false)}
					>
						<Icon name="ban" size={14} />{busy === 'deny' ? 'Denying…' : 'Deny & resume'}
					</button>
					<button
						type="button"
						class="btn btn-pri btn-sm"
						disabled={busy !== null}
						onclick={() => void handleResume(true)}
					>
						<Icon name="check" size={14} />{busy === 'approve' ? 'Resuming…' : 'Approve & resume'}
					</button>
				</div>
			</div>
		{:else}
			<p class="xs muted">Only someone with access to this machine can take over or resume it.</p>
		{/if}
	</section>
{:else if verifierLocked}
	<section
		class="card hitl-banner hitl-compact"
		class:console-mode={inConsole}
		role="status"
		aria-label="Verifier runbook active"
	>
		<div class="row g-8 min-0">
			<StatusBadge look={statusLook} />
			<span class="sm wrap-any">
				Verifier runbook is running. Automated input is locked until it finishes.
			</span>
		</div>
	</section>
{/if}

<style>
	.hitl-banner {
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 14px 16px;
		border-left: 3px solid var(--status-paused);
	}
	.hitl-compact {
		border-left-color: var(--status-busy);
		padding: 10px 14px;
	}
	.hitl-banner.console-mode {
		border-radius: 0;
		border-top: 0;
		border-right: 0;
		border-bottom: 1px solid var(--console-border);
		background: var(--console-toolbar);
		color: var(--console-foreground);
		box-shadow: none;
		flex: none;
	}
	.hitl-banner.console-mode .hitl-note {
		background: var(--console-input-background);
		border-color: var(--console-input-border);
		color: var(--console-foreground-strong);
	}
	.hitl-banner.console-mode .muted {
		color: var(--console-muted);
	}
	.hitl-top {
		align-items: center;
	}
	.hitl-title {
		font-size: 13.5px;
	}
	.hitl-reason {
		line-height: 1.45;
	}
	.hitl-summary {
		padding: 8px 10px;
		border-radius: var(--radius-sm);
		background: var(--muted);
		border: 1px solid var(--border);
	}
	.hitl-banner.console-mode .hitl-summary {
		background: var(--console-surface);
		border-color: var(--console-border);
	}
	.hitl-controls {
		display: flex;
		align-items: center;
		gap: 10px;
		flex-wrap: wrap;
	}
	.hitl-note {
		min-width: 0;
		flex: 1 1 200px;
		max-width: 100%;
	}
	.hitl-actions {
		min-width: 0;
		max-width: 100%;
	}
</style>
