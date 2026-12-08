<script lang="ts">
	import type { Machine } from '#lib/api/types/Machine.js';
	import { attempt, setShared } from '#lib/data/actions.js';
	import { AGENT_ACTIONS_AVAILABLE, AGENT_LATER, agentSupport } from '#lib/stubs/agent.js';
	import Tip from '#lib/ui/Tip.svelte';
	import { api } from '#lib/api/client.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { kindOf, osLabel, opensTerminal } from '#lib/domain/catalog.js';
	import { SHARE_HELP } from '#lib/domain/sharing.js';
	import { ago, dateOnly, dateTime, gb, plural, utcTitle } from '#lib/domain/format.js';
	import { machineStatus } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import GuestLogin from './GuestLogin.svelte';

	let {
		m,
		canUse,
		canManage,
		snapshotCount,
		ondelete,
		onagent
	}: { m: Machine; canUse: boolean; canManage: boolean; snapshotCount: number | undefined; ondelete: () => void; onagent: () => void } = $props();
	const session = getSession();
	const terminal = $derived(opensTerminal(m));
	const isOwner = $derived(m.owner_id === session.me.id);
	const agentPossible = $derived(agentSupport(kindOf(m.os, m.gpu)) !== 'none');

	const specs = $derived(
		[
			['System', osLabel(m)],
			['Size', `${gb(m.resources.memory_mib)} RAM, ${m.resources.vcpus} vCPU`],
			['Status', `${machineStatus(m.state, undefined).label} since ${dateTime(m.state_changed_at)} (${ago(m.state_changed_at)})`, '', utcTitle(m.state_changed_at)],
			['Disk', m.disk_used_gib != null ? `${m.disk_used_gib} GB used on the host, up to ${m.resources.disk_gib} GB` : `Up to ${m.resources.disk_gib} GB`],
			['IP address', m.ip_address ?? (m.state === 'running' ? 'Getting an address…' : 'Only while running'), m.ip_address ? 'mono' : ''],
			['Graphics card', m.gpu ? 'Shared graphics card' : 'Not used'],
			['Owner', `${session.nameOf(m.owner_id, m.owner_login)}${isOwner ? ' (you)' : ''}`],
			['Created', dateTime(m.created_at), '', utcTitle(m.created_at)],
			['Came from', m.imported ? 'Found on the host (made outside Testlab)' : 'Created in Testlab'],
			['Deletes itself', m.expires_at ? `Set for ${dateOnly(m.expires_at)}. Automatic deletion is coming soon; until then it stays.` : 'Never. Stays until you delete it.', '', m.expires_at ? utcTitle(m.expires_at) : undefined],
			['Shared with the team', m.shared ? 'Yes: every teammate can open and use it' : 'No: only the owner and admins can use it'],
			...(session.isAdmin ? [['Name on the host', m.backend_ref, 'mono']] : [])
		] as [string, string, string?, string?][]
	);

	// null = not edited: follow the machine's notes as they change live.
	let draft = $state<string | null>(null);
	let savingNotes = $state(false);
	const notesDirty = $derived(draft !== null && draft !== m.notes);
	async function saveNotes() {
		if (draft === null) return;
		savingNotes = true;
		const r = await attempt(() => api.updateMachine(m.id, { notes: draft ?? '' }), 'Couldn’t save the notes', saveNotes);
		savingNotes = false;
		if (r) {
			draft = null;
			toasts.success('Notes saved');
		}
	}
</script>

<div class="split">
	<div class="grow stack" style="gap:20px">
		<section class="card" style="padding:14px;display:flex;flex-direction:column;gap:10px" aria-label="Screen">
			<div class="screen" aria-hidden="true">
				{#if m.state === 'running'}
					<div class="glow"></div>
					<span class="screen-text">{terminal ? '>_' : ''}</span>
				{:else}
					<span class="screen-text muted"><Icon name="stop" size={26} /></span>
				{/if}
			</div>
			<div class="sm muted" style="display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap">
				{#if m.state === 'running'}
					<span>Running. {terminal ? 'Open the terminal' : 'Open the desktop'} to use it.</span>
					{#if canUse}<a href="/machines/{m.id}/console">{terminal ? 'Open terminal' : 'Open desktop'}</a>{/if}
				{:else}
					<span>The screen shows here while the machine is running.</span>
				{/if}
			</div>
		</section>

		{#if canUse && !m.imported && m.state !== 'creating'}<GuestLogin {m} />{/if}

		<section class="card pad stack" style="gap:14px" aria-labelledby="agent-t">
			<div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">
				<h2 id="agent-t" class="sec-title">ControlUp agent</h2>
				{#if m.agent_installed}
					<span class="badge s-run"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="4" fill="currentColor" /></svg>Installed</span>
				{:else}
					<span class="badge s-stop"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="currentColor" /></svg>Not installed</span>
				{/if}
			</div>
			<p class="sm muted">
				{#if m.agent_installed}Reporting to ControlUp.
				{:else if !agentPossible}There’s no agent installer for this system in Testlab yet.
				{:else}It isn’t reporting to ControlUp. {AGENT_ACTIONS_AVAILABLE ? '' : `Installing it from here is ${AGENT_LATER.toLowerCase()}; until then, install it inside the machine the usual way.`}{/if}
			</p>
			{#if m.agent_installed}
				<button type="button" class="btn btn-sec btn-sm" style="align-self:flex-start" onclick={onagent}>Manage agent</button>
			{:else if agentPossible && canUse}
				<Tip text={AGENT_LATER}><button type="button" class="btn btn-pri" disabled={!AGENT_ACTIONS_AVAILABLE} onclick={onagent}>Install agent</button></Tip>
			{/if}
		</section>

		<section class="card pad stack" style="gap:10px" aria-labelledby="notes-t">
			<h2 id="notes-t" class="sec-title">Notes</h2>
			{#if canManage}
				<label for="notes" class="sr-only">Notes about {m.name}</label>
				<textarea id="notes" class="input" rows="3" maxlength="4000" bind:value={() => draft ?? m.notes, (v) => (draft = v)} placeholder="What is this machine for? Anything teammates should know before touching it?"></textarea>
				<div class="row">
					<button type="button" class="btn btn-sec btn-sm" disabled={!notesDirty || savingNotes} onclick={saveNotes}>{savingNotes ? 'Saving…' : 'Save notes'}</button>
					{#if notesDirty}<button type="button" class="btn btn-gh btn-sm" onclick={() => (draft = null)}>Undo changes</button>{/if}
				</div>
			{:else}
				<p class="sm {m.notes ? '' : 'muted'}" style="white-space:pre-wrap">{m.notes || 'No notes.'}</p>
			{/if}
		</section>

		{#if canManage}
			<section class="card pad" aria-labelledby="del-t" style="display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap;border-color:color-mix(in srgb, var(--status-error) 35%, var(--border))">
				<div style="flex:1 1 320px">
					<h2 id="del-t" class="sec-title">Delete this machine</h2>
					{#if m.imported}
						<p class="sm muted" style="margin-top:2px">
							Testlab didn’t create this machine (it was found on the host), so it won’t delete it. An admin can remove it on the host itself if it’s really no longer needed.
						</p>
					{:else}
						<p class="sm muted" style="margin-top:2px">
							Removes the machine, its disk{snapshotCount ? ` and its ${plural(snapshotCount, 'snapshot')}` : ''} for good. Take what you need off it first.
						</p>
					{/if}
				</div>
				{#if !m.imported}
					<button type="button" class="btn btn-red outlined" onclick={ondelete}>Delete machine…</button>
				{/if}
			</section>
		{/if}
	</div>

	<section class="card pad side-col stack" style="gap:2px" aria-labelledby="det-t">
		<h2 id="det-t" class="sec-title" style="margin-bottom:8px">Details</h2>
		<dl style="margin:0">
			{#each specs as [k, v, cls, title], i (k)}
				<div style="display:flex;justify-content:space-between;gap:16px;padding:9px 0;font-size:13px;{i ? 'border-top:1px solid var(--border)' : ''}">
					<dt class="muted nowrap">{k}</dt>
					<dd class={cls} style="margin:0;text-align:right;overflow-wrap:anywhere" {title}>{v}</dd>
				</div>
			{/each}
		</dl>
		{#if canManage}
			<label class="check" style="padding-top:12px;border-top:1px solid var(--border)">
				<input type="checkbox" checked={m.shared} onchange={(e) => void setShared(m, e.currentTarget.checked)} />
				<span><span class="label">Share with team</span><span class="help" style="display:block;margin-top:2px">{SHARE_HELP}</span></span>
			</label>
		{/if}
	</section>
</div>

<style>
	.screen {
		position: relative;
		aspect-ratio: 16 / 8.5;
		border-radius: 8px;
		overflow: hidden;
		background: var(--console-background);
		display: grid;
		place-items: center;
		border: 1px solid var(--console-border);
	}
	.glow {
		position: absolute;
		inset: 0;
		background: linear-gradient(160deg, #123a6b, #0a1c38 60%, #081428);
		opacity: 0.9;
	}
	.screen-text {
		position: relative;
		font: 600 28px var(--font-mono);
		color: var(--console-foreground);
	}
</style>
