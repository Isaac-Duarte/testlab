<script lang="ts">
	// Agent profiles: admins create and edit tenant/code/method profiles; members see which
	// systems each profile covers.
	import { untrack } from 'svelte';
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import { agentProfilesQuery } from '#lib/data/agent.svelte.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { draftOf, newDraft, type ProfileDraft } from '#lib/domain/agent.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import DeleteProfileDialog from './DeleteProfileDialog.svelte';
	import ProfileEditor from './ProfileEditor.svelte';
	import ProfileList from './ProfileList.svelte';

	const session = getSession();
	const profiles = agentProfilesQuery();
	const list = $derived(profiles.data ?? []);

	// 'new' means an unsaved draft; null selects the first profile once loaded.
	let selId = $state<string | null>(null);
	const cur = $derived(selId === 'new' ? undefined : (list.find((p) => p.id === selId) ?? list[0]));
	const isNew = $derived(selId === 'new');
	const editKey = $derived(isNew ? 'new' : (cur?.id ?? ''));

	let draft = $state<ProfileDraft>(newDraft());
	let draftFor = $state('');
	$effect(() => {
		const key = editKey;
		untrack(() => {
			if (key === draftFor) return;
			draft = key === 'new' || !cur ? newDraft() : draftOf(cur);
			draftFor = key;
		});
	});

	const baseline = $derived(isNew ? newDraft() : cur ? draftOf(cur) : newDraft());
	const dirty = $derived(JSON.stringify(draft) !== JSON.stringify(baseline));

	let pendingPick = $state<string | null>(null);
	let deleteOpen = $state(false);

	function pick(id: string) {
		if (id === selId || (id !== 'new' && id === cur?.id && !isNew)) return;
		if (dirty) {
			pendingPick = id;
			return;
		}
		selId = id;
	}

	function discardAndPick() {
		const id = pendingPick;
		pendingPick = null;
		if (id !== null) selId = id;
	}

	function handleSaved(saved: AgentProfile) {
		draft = draftOf(saved);
		draftFor = saved.id;
		selId = saved.id;
	}
</script>

<svelte:head><title>Agent profiles · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Agent profiles</h1>
			<p class="lead">
				A ControlUp tenant, registration code and install method per OS. Chosen when creating a
				machine. Codes are visible to admins only. <LearnMore
					page="agentProfiles"
					about="agent profiles"
				/>
			</p>
		</div>
		{#if session.isAdmin}<button type="button" class="btn btn-sec" onclick={() => pick('new')}>
				<Icon name="plus" />New profile
			</button>{/if}
	</div>

	{#if profiles.isPending}
		<div class="split">
			<div class="side-col"><Skeleton h="220px" r="10px" /></div>
			<div class="grow"><Skeleton h="420px" r="10px" /></div>
		</div>
	{:else if profiles.isError}
		<ErrorNote
			error={profiles.error}
			context="Couldn’t load the agent profiles"
			onretry={() => profiles.refetch()}
		/>
	{:else if !session.isAdmin}
		<ProfileList {list} isAdmin={false} />
	{:else}
		<div class="split">
			<ProfileList
				{list}
				isAdmin
				selectedId={cur?.id}
				{isNew}
				draftName={draft.name}
				onpick={pick}
			/>

			{#if isNew || cur}
				<ProfileEditor
					{cur}
					{isNew}
					bind:draft
					{dirty}
					nameOf={(id: string | null | undefined, fb?: string) => session.nameOf(id, fb)}
					onsaved={handleSaved}
					onreset={() => (draft = isNew || !cur ? newDraft() : draftOf(cur))}
					oncancelNew={() => ((selId = null), (draftFor = ''))}
					onrequestDelete={() => (deleteOpen = true)}
				/>
			{/if}
		</div>
	{/if}
</div>

{#if cur && !isNew}
	<DeleteProfileDialog bind:open={deleteOpen} profile={cur} ondeleted={() => (selId = null)} />
{/if}

<Dialog
	bind:open={
		() => pendingPick !== null,
		(v) => {
			if (!v) pendingPick = null;
		}
	}
	alert
	title="Discard unsaved changes?"
	description="You have unsaved edits to this profile. Switching now will lose them."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (pendingPick = null)}>
			Keep editing
		</button>
		<button type="button" class="btn btn-des" onclick={discardAndPick}>Discard changes</button>
	{/snippet}
</Dialog>
