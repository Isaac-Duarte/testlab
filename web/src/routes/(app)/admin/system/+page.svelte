<script lang="ts">
	// Admin System tabbed workspace (`/admin/system`):
	// - Health & storage (default): control plane health, fleet summary, and storage locations
	// - Lifecycle & retention: VM automatic cleanup, data retention policies, and orphan GC
	// - Alerts: outbound alerting webhooks and delivery history
	// - Audit log: filterable, paginated system-wide audit trail
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { Tabs } from 'bits-ui';
	import { getSession, webhooksQuery } from '#lib/data/queries.svelte.js';
	import LifecycleSettings from '#lib/host/LifecycleSettings.svelte';
	import AuditLogSection from './AuditLogSection.svelte';
	import RetentionSection from './RetentionSection.svelte';
	import SystemHealthSection from './SystemHealthSection.svelte';
	import WebhooksSection from './WebhooksSection.svelte';

	const session = getSession();
	const webhooks = webhooksQuery(() => session.canManageInfra);

	type SystemTab = 'health' | 'lifecycle' | 'alerts' | 'audit';
	const TABS: readonly SystemTab[] = ['health', 'lifecycle', 'alerts', 'audit'];

	const activeTab = $derived.by<SystemTab>(() => {
		const raw = page.url.searchParams.get('tab') as SystemTab | null;
		if (raw === 'audit' && !session.isAdmin) return 'health';
		return raw && TABS.includes(raw) ? raw : 'health';
	});

	function switchTab(next: string) {
		const t = next as SystemTab;
		if (t === activeTab) return;
		if (t === 'audit' && !session.isAdmin) return;
		const u = new URL(page.url.href);
		if (t === 'health') u.searchParams.delete('tab');
		else u.searchParams.set('tab', t);
		void goto(u, { replace: true, reset: false });
	}

	const webhookCount = $derived((webhooks.data ?? []).length);
</script>

<svelte:head><title>System · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>System</h1>
			<p class="lead">
				Control plane health, storage, lifecycle cleanup, retention, alerts{session.isAdmin
					? ', and the audit log'
					: ''}.
			</p>
		</div>
		{#if session.canManageInfra}
			<a class="btn btn-sec" href="/admin/nodes">Manage nodes</a>
		{/if}
	</div>

	{#if !session.canManageInfra}
		<div class="note info">
			<span>
				Admins and operators only. Ask an admin to view system health, retention, or alerts.
			</span>
		</div>
	{:else}
		<div class="sys-tabs">
			<Tabs.Root value={activeTab} onValueChange={switchTab}>
				<Tabs.List class="tabs" aria-label="System sections">
					<Tabs.Trigger class="tab" value="health">Health &amp; storage</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="lifecycle">Lifecycle &amp; retention</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="alerts">
						Alerts{#if webhookCount > 0}<span class="count">{webhookCount}</span>{/if}
					</Tabs.Trigger>
					{#if session.isAdmin}
						<Tabs.Trigger class="tab" value="audit">Audit log</Tabs.Trigger>
					{/if}
				</Tabs.List>

				<Tabs.Content value="health" class="tab-panel stack g-20">
					<SystemHealthSection />
				</Tabs.Content>

				<Tabs.Content value="lifecycle" class="tab-panel stack g-20">
					<div class="reveal-rise" style="--i:0">
						<LifecycleSettings />
					</div>
					<div class="reveal-rise" style="--i:1">
						<RetentionSection />
					</div>
				</Tabs.Content>

				<Tabs.Content value="alerts" class="tab-panel">
					<WebhooksSection />
				</Tabs.Content>

				{#if session.isAdmin}
					<Tabs.Content value="audit" class="tab-panel">
						<AuditLogSection />
					</Tabs.Content>
				{/if}
			</Tabs.Root>
		</div>
	{/if}
</div>

<style>
	.sys-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
</style>
