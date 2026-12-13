<script lang="ts">
	import { Popover } from 'bits-ui';
	import { page } from '$app/state';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { isoUploads } from '#lib/data/iso-uploads.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { live } from '#lib/data/live.svelte.js';
	import type { Session } from '#lib/data/queries.svelte.js';
	import { theme } from '#lib/data/theme.svelte.js';
	import { initials } from '#lib/domain/format.js';
	import { roleLabel } from '#lib/domain/roles.js';
	import Icon from '#lib/ui/Icon.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import type { IconName } from '#lib/ui/icons.js';
	import JobsPanel from './JobsPanel.svelte';
	import Logo from './Logo.svelte';

	let { session, machines }: { session: Session; machines: Machine[] | undefined } = $props();

	const path = $derived(page.url.pathname);
	// Archived machines aren't on the host: the count matches the Mine filter.
	const mineCount = $derived(session.mine(machines).filter((m) => m.state !== 'archived').length);

	function current(href: string) {
		if (href === '/') return path === '/' || path.startsWith('/machines');
		return path === href || path.startsWith(`${href}/`);
	}

	// `tour`: what the first-login tour points at (Tour.svelte).
	const main: { href: string; icon: IconName; label: string; tour?: string }[] = [
		{ href: '/', icon: 'machines', label: 'Machines', tour: 'machines' },
		{ href: '/images', icon: 'images', label: 'Images', tour: 'images' },
		{ href: '/software', icon: 'software', label: 'Software' },
		{ href: '/tokens', icon: 'key', label: 'API tokens' },
		{ href: '/settings/security', icon: 'shield', label: 'Security' },
		{ href: '/help', icon: 'help', label: 'Help', tour: 'help' }
	];
	const adminLinks = $derived.by(() => {
		const items: { href: string; icon: IconName; label: string }[] = [];
		if (session.canManageInfra) {
			items.push({ href: '/admin/nodes', icon: 'nodes', label: 'Nodes' });
		}
		if (session.isAdmin) {
			items.push({ href: '/admin/team', icon: 'team', label: 'Team' });
		}
		if (session.canManageInfra) {
			items.push({ href: '/admin/system', icon: 'system', label: 'System' });
		}
		return items;
	});
	const activeJobs = $derived(jobs.active.length);
	const activeUploads = $derived(isoUploads.activeCount);
	const activeTotal = $derived(activeJobs + activeUploads);
</script>

<div class="side-rail">
	<aside class="side" aria-label="Testlab navigation">
		<a
			href="/"
			aria-label="testlab home: Machines"
			style="display:flex;align-items:center;gap:8px;padding:2px 10px 14px;text-decoration:none;color:var(--foreground)"
		>
			<Logo />
		</a>
		<nav class="nav" aria-label="Main">
			{#each main as l (l.href)}
				<a href={l.href} aria-current={current(l.href) ? 'page' : undefined} data-tour={l.tour}>
					<Icon name={l.icon} size={18} /><span>{l.label}</span>
					{#if l.href === '/' && mineCount}<span
							class="count hide-sm"
							style="margin-left:auto"
							aria-label="{mineCount} of yours"
						>
							{mineCount}
						</span>{/if}
				</a>
			{/each}
		</nav>
		{#if adminLinks.length > 0}
			<div class="nav-label" id="admin-nav">{session.isAdmin ? 'Admin' : 'Operations'}</div>
			<nav class="nav" aria-labelledby="admin-nav">
				{#each adminLinks as l (l.href)}
					<a href={l.href} aria-current={current(l.href) ? 'page' : undefined}>
						<Icon name={l.icon} size={18} /><span>{l.label}</span>
					</a>
				{/each}
			</nav>
		{/if}

		<!-- Narrow screens: the sidebar is a top bar; jobs, reconnect notice, and theme collapse into compact controls. -->
		<div class="show-sm row" style="margin-left:auto;gap:4px">
			{#if live.status === 'reconnecting'}
				<span
					class="badge s-busy"
					role="status"
					title="Live updates paused. Reconnecting…"
					aria-label="Live updates paused. Reconnecting…"
				>
					<Icon name="refresh" size={13} />Reconnecting…
				</span>
			{/if}
			{#if activeTotal}
				<Popover.Root>
					<Popover.Trigger
						class="badge s-busy jobs-trigger"
						title={activeUploads && !activeJobs
							? 'ISO uploads in progress'
							: activeUploads
								? 'Active jobs and ISO uploads'
								: 'Jobs running on the server'}
						aria-label={activeUploads && !activeJobs
							? `${activeUploads} ${activeUploads === 1 ? 'upload' : 'uploads'} in progress`
							: activeUploads
								? `${activeJobs} ${activeJobs === 1 ? 'job' : 'jobs'} and ${activeUploads} ${activeUploads === 1 ? 'upload' : 'uploads'} active`
								: `${activeJobs} ${activeJobs === 1 ? 'job' : 'jobs'} running on the server`}
					>
						<StatusShape shape="ring" />{#if activeUploads && !activeJobs}{activeUploads}
							{activeUploads === 1 ? 'upload' : 'uploads'}{:else}{activeTotal}
							{activeTotal === 1 ? 'job' : 'jobs'}{/if}
					</Popover.Trigger>
					<Popover.Portal>
						<Popover.Content class="popover jobs-popover" align="end" sideOffset={8}>
							<JobsPanel {machines} bare />
						</Popover.Content>
					</Popover.Portal>
				</Popover.Root>
			{/if}
			<button
				type="button"
				class="btn btn-gh btn-icon btn-sm"
				onclick={() => theme.toggle()}
				aria-label={theme.current === 'dark' ? 'Use light theme' : 'Use dark theme'}
			>
				<Icon name={theme.current === 'dark' ? 'sun' : 'moon'} />
			</button>
		</div>

		<div class="hide-sm side-foot">
			<JobsPanel {machines} />
			{#if live.status === 'reconnecting'}
				<p
					class="xs"
					role="status"
					style="display:flex;gap:6px;align-items:flex-start;color:var(--status-busy-text);padding:0 6px"
				>
					<Icon name="refresh" size={14} />Live updates paused. Reconnecting…
				</p>
			{/if}
			<div style="display:flex;gap:10px;align-items:center;padding:4px 6px">
				<span class="avatar" aria-hidden="true">{initials(session.me.display_name)}</span>
				<span style="display:flex;flex-direction:column;line-height:1.35;flex:1;min-width:0">
					<span
						style="font-weight:600;font-size:13px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap"
						title="{session.me.display_name} ({session.me.login})"
					>
						{session.me.display_name}
					</span>
					<span class="xs muted">{roleLabel(session.role)}</span>
				</span>
				<button
					type="button"
					class="btn btn-gh btn-icon btn-sm"
					onclick={() => theme.toggle()}
					aria-label={theme.current === 'dark' ? 'Use light theme' : 'Use dark theme'}
					title={theme.current === 'dark' ? 'Use light theme' : 'Use dark theme'}
				>
					<Icon name={theme.current === 'dark' ? 'sun' : 'moon'} />
				</button>
			</div>
		</div>
	</aside>
</div>

<style>
	:global(.jobs-trigger) {
		border: 0;
		cursor: pointer;
		font-family: inherit;
	}
	:global(.popover.jobs-popover) {
		width: min(300px, calc(100vw - 24px));
	}
</style>
