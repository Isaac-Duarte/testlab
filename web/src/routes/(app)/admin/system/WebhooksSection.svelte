<script lang="ts">
	// Admin outbound alerting webhooks section: list endpoints, inline add/edit composer,
	// test delivery with instant status feedback, and expandable delivery history.
	import type { WebhookEndpoint } from '#lib/api/types/WebhookEndpoint.js';
	import type { WebhookEventKind } from '#lib/api/types/WebhookEventKind.js';
	import type { WebhookFormat } from '#lib/api/types/WebhookFormat.js';
	import type { WebhookTestResponse } from '#lib/api/types/WebhookTestResponse.js';
	import { webhooksApi } from '#lib/api/webhooks.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { getSession, webhooksQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import WebhookDeliveriesTray from './WebhookDeliveriesTray.svelte';

	const EVENT_OPTIONS: readonly { kind: WebhookEventKind; label: string; help: string }[] = [
		{ kind: 'hitl_requested', label: 'Approval requested', help: 'Agent pauses for human review.' },
		{ kind: 'node_offline', label: 'Node offline', help: 'Compute node disconnects.' },
		{ kind: 'node_online', label: 'Node online', help: 'Compute node reconnects.' },
		{ kind: 'node_disk_low', label: 'Node disk low', help: 'Free disk drops below threshold.' },
		{ kind: 'node_high_load', label: 'Node high load', help: 'Sustained CPU/load saturation.' },
		{ kind: 'machine_expiring', label: 'Machine expiring', help: 'Auto-delete reminder.' },
		{ kind: 'job_failed', label: 'Job failed', help: 'Background machine or image job fails.' }
	];

	const FORMAT_LABELS: Record<WebhookFormat, string> = {
		generic: 'Generic JSON',
		slack: 'Slack',
		discord: 'Discord'
	};

	const session = getSession();
	const webhooks = webhooksQuery(() => session.canManageInfra);

	let composerOpen = $state(false);
	let editing = $state<WebhookEndpoint | null>(null);
	let name = $state('');
	let url = $state('');
	let format = $state<WebhookFormat>('generic');
	let secret = $state('');
	let clearSecret = $state(false);
	let selectedEvents = $state<WebhookEventKind[]>(['node_offline', 'job_failed']);
	let enabled = $state(true);
	let saving = $state(false);
	let formError = $state<unknown>(null);

	let testingId = $state<string | null>(null);
	let testResults = $state<Record<string, WebhookTestResponse>>({});
	let expandedDeliveries = $state<Record<string, boolean>>({});
	let deleteTarget = $state<WebhookEndpoint | null>(null);
	let deleteBusy = $state(false);

	function eventLabel(kind: WebhookEventKind): string {
		return EVENT_OPTIONS.find((o) => o.kind === kind)?.label ?? kind;
	}

	function openAdd() {
		editing = null;
		name = '';
		url = '';
		format = 'generic';
		secret = '';
		clearSecret = false;
		selectedEvents = ['node_offline', 'job_failed', 'hitl_requested'];
		enabled = true;
		formError = null;
		composerOpen = true;
	}

	function openEdit(wh: WebhookEndpoint) {
		editing = wh;
		name = wh.name;
		url = wh.url;
		format = wh.format;
		secret = '';
		clearSecret = false;
		selectedEvents = [...wh.events];
		enabled = wh.enabled;
		formError = null;
		composerOpen = true;
	}

	function closeComposer() {
		if (saving) return;
		composerOpen = false;
		editing = null;
		formError = null;
	}

	function toggleEvent(kind: WebhookEventKind) {
		if (selectedEvents.includes(kind)) {
			selectedEvents = selectedEvents.filter((k) => k !== kind);
		} else {
			selectedEvents = [...selectedEvents, kind];
		}
	}

	const validationError = $derived.by(() => {
		const trimmedName = name.trim();
		const trimmedUrl = url.trim();
		if (!trimmedName) return 'Enter a webhook name.';
		if (trimmedName.length > 64) return 'Name must be 64 characters or fewer.';
		if (!trimmedUrl) return 'Enter a destination URL.';
		if (!/^https?:\/\//i.test(trimmedUrl)) return 'URL must start with https:// or http://.';
		if (selectedEvents.length === 0) return 'Select at least one event.';
		return '';
	});

	async function submitComposer(e: SubmitEvent) {
		e.preventDefault();
		if (saving || validationError) return;
		saving = true;
		formError = null;
		try {
			if (editing) {
				await webhooksApi.update(editing.id, {
					name: name.trim(),
					url: url.trim(),
					format,
					events: selectedEvents,
					enabled,
					...(clearSecret ? { secret: '' } : secret.trim() ? { secret: secret.trim() } : {})
				});
				toasts.success(`Updated webhook “${name.trim()}”`);
			} else {
				await webhooksApi.create({
					name: name.trim(),
					url: url.trim(),
					format,
					events: selectedEvents,
					enabled,
					...(secret.trim() ? { secret: secret.trim() } : {})
				});
				toasts.success(`Added webhook “${name.trim()}”`);
			}
			composerOpen = false;
			editing = null;
			void refresh(keys.webhooks);
			void refresh(['audit']);
		} catch (err) {
			formError = err;
		} finally {
			saving = false;
		}
	}

	async function sendTest(wh: WebhookEndpoint) {
		if (testingId) return;
		testingId = wh.id;
		const res = await attempt(() => webhooksApi.test(wh.id), `Couldn’t test “${wh.name}”`);
		testingId = null;
		if (res) {
			testResults = { ...testResults, [wh.id]: res };
			if (res.ok) {
				toasts.success(
					`Test delivered to “${wh.name}”`,
					`${res.status_code ? `HTTP ${res.status_code} · ` : ''}${res.duration_ms} ms`
				);
			} else {
				toasts.error(
					`Test failed for “${wh.name}”`,
					res.error ??
						(res.status_code ? `Endpoint returned HTTP ${res.status_code}.` : 'Request failed.'),
					'Check the destination URL and recent deliveries for details.'
				);
			}
			void refresh(keys.webhookDeliveries(wh.id));
		}
	}

	async function confirmDelete() {
		const wh = deleteTarget;
		if (!wh || deleteBusy) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await webhooksApi.delete(wh.id);
			return true;
		}, `Couldn’t delete “${wh.name}”`);
		deleteBusy = false;
		if (ok) {
			deleteTarget = null;
			toasts.success(`Deleted webhook “${wh.name}”`);
			void refresh(keys.webhooks);
			void refresh(['audit']);
		}
	}
</script>

<section class="card pad stack g-16" aria-labelledby="webhooks-t">
	<div class="between">
		<div class="min-0">
			<h2 id="webhooks-t" class="sec-title">Webhooks</h2>
			<p class="sm muted" style="margin-top:2px">
				Send outbound HTTP notifications for node health, approvals, expiring machines, and failed
				jobs.
			</p>
		</div>
		{#if !composerOpen}
			<button type="button" class="btn btn-pri btn-sm" onclick={openAdd}>
				<Icon name="plus" size={14} />Add webhook
			</button>
		{/if}
	</div>

	{#if composerOpen}
		<form class="composer stack g-14 tray-in" onsubmit={submitComposer}>
			<div class="between-sm" style="align-items:center">
				<h3 class="sm semi">{editing ? `Edit “${editing.name}”` : 'Add webhook'}</h3>
				<button
					type="button"
					class="btn btn-gh btn-sm btn-icon"
					aria-label="Close webhook form"
					disabled={saving}
					onclick={closeComposer}
				>
					<Icon name="x" size={14} />
				</button>
			</div>

			<div class="wh-grid">
				<div class="field min-0">
					<label class="label" for="wh-name">Name</label>
					<input
						id="wh-name"
						class="input"
						type="text"
						maxlength="64"
						placeholder="Ops Slack"
						bind:value={name}
						required
					/>
				</div>
				<div class="field min-0">
					<label class="label" for="wh-format">Payload format</label>
					<select id="wh-format" class="input" bind:value={format}>
						<option value="generic">Generic JSON</option>
						<option value="slack">Slack</option>
						<option value="discord">Discord</option>
					</select>
				</div>
			</div>

			<div class="field min-0">
				<label class="label" for="wh-url">Destination URL</label>
				<input
					id="wh-url"
					class="input mono"
					type="url"
					placeholder="https://hooks.slack.com/services/…"
					bind:value={url}
					required
				/>
				<span class="help">
					Must be a public HTTPS endpoint (private/loopback addresses are blocked).
				</span>
			</div>

			<div class="field min-0">
				<label class="label" for="wh-secret">
					Signing secret <span class="opt">(optional)</span>
				</label>
				<input
					id="wh-secret"
					class="input mono"
					type="password"
					autocomplete="new-password"
					placeholder={editing?.has_secret
						? 'Leave blank to keep existing secret'
						: 'Shared HMAC-SHA256 secret'}
					disabled={clearSecret}
					bind:value={secret}
				/>
				<span class="help">
					Sent as <code class="mono">X-Testlab-Signature-256</code> on deliveries when set.
				</span>
				{#if editing?.has_secret}
					<label class="check" style="margin-top:4px">
						<input type="checkbox" bind:checked={clearSecret} />
						<span class="xs muted">Remove existing signing secret</span>
					</label>
				{/if}
			</div>

			<fieldset class="events-fieldset stack g-8">
				<legend class="label">Events</legend>
				<div class="events-grid">
					{#each EVENT_OPTIONS as opt (opt.kind)}
						<label class="check event-opt">
							<input
								type="checkbox"
								checked={selectedEvents.includes(opt.kind)}
								onchange={() => toggleEvent(opt.kind)}
							/>
							<span>
								<span class="sm medium">{opt.label}</span>
								<span class="xs muted" style="display:block">{opt.help}</span>
							</span>
						</label>
					{/each}
				</div>
			</fieldset>

			<label class="check">
				<input type="checkbox" bind:checked={enabled} />
				<span class="sm">Enabled</span>
			</label>

			{#if formError}
				<ErrorNote error={formError} context="Couldn’t save webhook" />
			{/if}

			<div class="row g-8">
				<button type="submit" class="btn btn-pri btn-sm" disabled={saving || !!validationError}>
					{saving ? 'Saving…' : editing ? 'Save changes' : 'Create webhook'}
				</button>
				<button type="button" class="btn btn-gh btn-sm" disabled={saving} onclick={closeComposer}>
					Cancel
				</button>
				{#if validationError}
					<span class="xs muted">{validationError}</span>
				{/if}
			</div>
		</form>
	{/if}

	{#if webhooks.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="76px" r="8px" />
			<Skeleton h="76px" r="8px" />
		</div>
	{:else if webhooks.isError}
		<ErrorNote
			error={webhooks.error}
			context="Couldn’t load webhooks"
			onretry={() => webhooks.refetch()}
		/>
	{:else if !webhooks.data || webhooks.data.length === 0}
		<p class="sm muted">No webhooks configured yet. Add one to receive fleet alerts.</p>
	{:else}
		<div class="stack g-12">
			{#each webhooks.data as wh (wh.id)}
				{@const testRes = testResults[wh.id]}
				<article class="wh-card stack g-10">
					<div class="between">
						<div class="stack g-4 min-0">
							<div class="row g-8">
								<h3 class="sm semi wrap-any">{wh.name}</h3>
								<StatusBadge
									look={wh.enabled
										? { tone: 'run', shape: 'circle', label: 'Enabled' }
										: { tone: 'stop', shape: 'square', label: 'Paused' }}
								/>
								<span class="chip">{FORMAT_LABELS[wh.format]}</span>
								{#if wh.has_secret}
									<span class="chip">Signed</span>
								{/if}
							</div>
							<p class="xs mono muted wrap-any">{wh.url}</p>
						</div>
						<div class="row g-6">
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={testingId !== null}
								onclick={() => void sendTest(wh)}
							>
								{testingId === wh.id ? 'Testing…' : 'Test'}
							</button>
							<button type="button" class="btn btn-gh btn-sm" onclick={() => openEdit(wh)}>
								Edit
							</button>
							<button type="button" class="btn btn-red btn-sm" onclick={() => (deleteTarget = wh)}>
								Delete
							</button>
						</div>
					</div>

					<div class="between-sm" style="align-items:center;flex-wrap:wrap">
						<div class="row g-6">
							{#each wh.events as ev (ev)}
								<span class="chip">{eventLabel(ev)}</span>
							{/each}
						</div>
						<button
							type="button"
							class="disclosure-btn"
							aria-expanded={!!expandedDeliveries[wh.id]}
							onclick={() => (expandedDeliveries[wh.id] = !expandedDeliveries[wh.id])}
						>
							<span>Recent deliveries</span>
							<Icon name="chevronDown" size={14} />
						</button>
					</div>

					{#if testRes}
						<div class="row g-8 xs num test-feedback">
							<span class="chip {testRes.ok ? 'ok' : 'err-chip'}">
								<StatusShape shape={testRes.ok ? 'circle' : 'square'} size={8} />
								Test {testRes.ok ? 'delivered' : 'failed'}{testRes.status_code !== undefined
									? ` · HTTP ${testRes.status_code}`
									: ''} · {testRes.duration_ms} ms
							</span>
							{#if testRes.error}
								<span class="err-text wrap-any">{testRes.error}</span>
							{/if}
						</div>
					{/if}

					{#if expandedDeliveries[wh.id]}
						<WebhookDeliveriesTray webhookId={wh.id} webhookName={wh.name} />
					{/if}
				</article>
			{/each}
		</div>
	{/if}
</section>

<Dialog
	bind:open={
		() => !!deleteTarget,
		(v) => {
			if (!v && !deleteBusy) deleteTarget = null;
		}
	}
	alert
	title={deleteTarget ? `Delete webhook “${deleteTarget.name}”?` : 'Delete webhook?'}
	description="Stops all future notifications to this URL and removes its delivery history."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteBusy}
			onclick={() => (deleteTarget = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteBusy}
			onclick={() => void confirmDelete()}
		>
			{deleteBusy ? 'Deleting…' : 'Delete webhook'}
		</button>
	{/snippet}
</Dialog>

<style>
	.composer {
		padding: 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.wh-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px;
	}
	.events-fieldset {
		border: 0;
		margin: 0;
		padding: 0;
	}
	.events-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(210px, 100%), 1fr));
		gap: 10px 16px;
	}
	.event-opt {
		align-items: flex-start;
	}
	.wh-card {
		padding: 14px 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--card);
	}
	.test-feedback {
		padding-top: 2px;
	}
	.err-chip {
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
</style>
