<script lang="ts">
	// Agent profiles (admins). labd has no profile endpoints yet: the profiles are the
	// sample data in #lib/stubs/agent.ts, edited in this page only, under a Coming soon banner.
	// The "Where do I find the registration code?" text is a real org setting (ADR-0002 #12):
	// everyone reads it, admins edit and save it.
	import { createQuery } from '@tanstack/svelte-query';
	import { getSetting, putSetting } from '#lib/api/settings.js';
	import { toUiError } from '#lib/api/errors.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { renderMarkdown } from '#lib/domain/markdown.js';
	import { DEFAULT_CODE_HELP, SAMPLE_PROFILES, NO_GUIDED_STEPS, methodLabel, type AgentProfile, type InstallMethod } from '#lib/stubs/agent.js';
	import ComingSoon from '#lib/ui/ComingSoon.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	const session = getSession();
	const LATER = 'Saving arrives in a later release';

	let profiles = $state<AgentProfile[]>(structuredClone(SAMPLE_PROFILES));
	let selId = $state(SAMPLE_PROFILES[0].id);
	const cur = $derived(profiles.find((p) => p.id === selId) ?? profiles[0]);
	let revealed = $state(false);
	$effect(() => {
		void selId;
		revealed = false;
	});

	const OSES: { key: keyof AgentProfile['methods']; name: string; kind: 'win' | 'linux' | 'cros' | 'mac' }[] = [
		{ key: 'windows', name: 'Windows', kind: 'win' },
		{ key: 'linux', name: 'Linux (Ubuntu)', kind: 'linux' },
		{ key: 'chrome_os', name: 'ChromeOS', kind: 'cros' },
		{ key: 'mac_os', name: 'macOS', kind: 'mac' }
	];

	function setMethod(key: keyof AgentProfile['methods'], kind: InstallMethod['kind']) {
		const m = cur.methods[key];
		if (m.kind === kind) return;
		cur.methods[key] =
			kind === 'automatic'
				? { kind, installer: key === 'windows' ? 'agent-x64.msi' : 'agent-amd64.deb', command: '' }
				: kind === 'guided'
					? { kind, steps: [] }
					: { kind: 'none' };
	}

	// ---- Code help (admin-editable Markdown) ----
	const help = createQuery(() => ({ queryKey: ['settings', 'agent_code_help'], queryFn: () => getSetting('agent_code_help', DEFAULT_CODE_HELP) }));
	let helpDraft = $state<string | null>(null);
	let helpTab = $state<'write' | 'preview'>('write');
	let helpSaving = $state(false);
	const helpText = $derived(help.data?.value ?? DEFAULT_CODE_HELP);
	async function saveHelp() {
		if (helpDraft == null) return;
		helpSaving = true;
		try {
			await putSetting('agent_code_help', helpDraft);
			toasts.success('Help text saved', 'Everyone sees the new text now.');
			helpDraft = null;
			void help.refetch();
		} catch (e) {
			// Keep the draft open so nothing typed is lost.
			const u = toUiError(e, 'Couldn’t save the help text');
			toasts.error(u.title, u.detail, u.hint);
		}
		helpSaving = false;
	}
</script>

<svelte:head><title>Agent profiles · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Agent profiles</h1>
			<p class="lead">A profile is a ControlUp tenant plus its registration code. Teammates pick a profile when they create a machine and Testlab installs the agent for them. Only admins can see the codes.</p>
		</div>
		{#if session.isAdmin}<Tip text={LATER}><button type="button" class="btn btn-sec" disabled><Icon name="plus" />New profile</button></Tip>{/if}
	</div>

	<ComingSoon what="Agent profiles" />

	<div class="split">
		<section aria-label="Profiles" class="stack" style="gap:10px;flex:1 1 280px;max-width:360px">
			{#each profiles as p (p.id)}
				<button type="button" class="tile" aria-pressed={p.id === selId} onclick={() => (selId = p.id)} style="gap:4px">
					<span class="row" style="gap:8px"><span style="font-weight:600;font-size:15px">{p.name}</span>{#if p.isDefault}<span class="chip accent">Default</span>{/if}</span>
					<span class="sm muted">Reports to {p.tenant}</span>
					<span class="xs muted">{p.usedBy === 0 ? 'Not used by any machine' : p.usedBy === 1 ? 'Used by 1 machine' : `Used by ${p.usedBy} machines`}</span>
				</button>
			{/each}
			<div class="note"><span>Changing a profile only affects new installs. Machines that already have the agent keep reporting where they did.</span></div>
		</section>

		<section class="card pad grow stack" aria-labelledby="prof-t" style="gap:18px">
			<h2 id="prof-t" class="sec-title">{cur.name}</h2>
			<div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:14px">
				<div class="field"><label class="label" for="pname">Profile name</label><input id="pname" class="input" bind:value={cur.name} disabled={!session.isAdmin} /><span class="help">Shown to teammates in the New machine wizard.</span></div>
				<div class="field"><label class="label" for="ptenant">Tenant</label><input id="ptenant" class="input" bind:value={cur.tenant} disabled={!session.isAdmin} /><span class="help">Your label for the ControlUp tenant it reports to.</span></div>
			</div>

			{#if session.isAdmin}
				<div class="field">
					<label class="label" for="pcode">Registration code</label>
					<div class="row">
						<!-- Never a password input: hidden is read-only masked text; Show swaps in the real value. -->
						<input id="pcode" class="input mono" type="text" readonly value={revealed ? cur.codeHint.replace(/•{4}-•{4}/, 'ABCD-EFGH') : cur.codeHint} aria-label={revealed ? 'Registration code' : 'Registration code, hidden'} aria-describedby="pcode-help" style="max-width:260px" />
						<button type="button" class="btn btn-sec" aria-pressed={revealed} onclick={() => (revealed = !revealed)}><Icon name="eye" />{revealed ? 'Hide' : 'Show'}</button>
						<Tip text={LATER}><button type="button" class="btn btn-gh" disabled>Replace</button></Tip>
					</div>
					<span id="pcode-help" class="help">Sample code. Each time an admin shows a real code, it’s written to the audit log.</span>
				</div>
			{/if}

			<details class="codehelp" open>
				<summary>Where do I find the registration code?</summary>
				{#if help.isPending}
					<Skeleton h="60px" />
				{:else if helpDraft != null}
					<div class="stack" style="gap:8px;margin-top:10px">
						<div class="seg" role="group" aria-label="Edit or preview">
							<button type="button" aria-pressed={helpTab === 'write'} onclick={() => (helpTab = 'write')}>Write</button>
							<button type="button" aria-pressed={helpTab === 'preview'} onclick={() => (helpTab = 'preview')}>Preview</button>
						</div>
						{#if helpTab === 'write'}
							<label class="sr-only" for="help-md">Help text (Markdown)</label>
							<textarea id="help-md" class="input mono" rows="8" bind:value={helpDraft}></textarea>
							<span class="help">Markdown: **bold**, *italic*, `code`, [links](https://…), and lists starting with “- ” or “1. ”.</span>
						{:else}
							<!-- eslint-disable-next-line svelte/no-at-html-tags -- renderMarkdown escapes all HTML -->
							<div class="md sm">{@html renderMarkdown(helpDraft)}</div>
						{/if}
						<div class="row">
							<button type="button" class="btn btn-pri btn-sm" disabled={helpSaving} onclick={saveHelp}>{helpSaving ? 'Saving…' : 'Save'}</button>
							<button type="button" class="btn btn-gh btn-sm" onclick={() => (helpDraft = null)}>Cancel</button>
						</div>
					</div>
				{:else}
					<!-- eslint-disable-next-line svelte/no-at-html-tags -- renderMarkdown escapes all HTML -->
					<div class="md sm" style="margin-top:8px">{@html renderMarkdown(helpText)}</div>
					{#if help.isError}<p class="xs muted">Couldn’t load the saved text, so this is the default.</p>
					{:else if help.data?.isDefault}<p class="xs muted">Default text{session.isAdmin ? ': edit it to match how your team finds its codes' : ''}.</p>
					{:else if help.data?.updated_at}<p class="xs muted">Last changed by {help.data.updated_by ?? 'an admin'} on {new Date(help.data.updated_at).toLocaleDateString(undefined, { dateStyle: 'medium' })}.</p>{/if}
					{#if session.isAdmin}<button type="button" class="link-btn sm" onclick={() => ((helpDraft = helpText), (helpTab = 'write'))}><Icon name="edit" size={14} />Edit</button>{/if}
				{/if}
			</details>

			<fieldset class="stack" style="gap:12px;border:0;padding:0;margin:0">
				<legend class="label" style="margin-bottom:8px">How the agent goes on, per system</legend>
				{#each OSES as o (o.key)}
					{@const m = cur.methods[o.key]}
					<div class="method">
						<div class="row" style="gap:10px;justify-content:space-between">
							<span class="row" style="gap:10px"><OsIcon kind={o.kind} size="sm" /><span style="font-weight:600">{o.name}</span></span>
							<div class="seg" role="group" aria-label="Install method for {o.name}">
								<button type="button" aria-pressed={m.kind === 'automatic'} disabled={!session.isAdmin || o.key === 'chrome_os' || o.key === 'mac_os'} onclick={() => setMethod(o.key, 'automatic')}>Automatic</button>
								<button type="button" aria-pressed={m.kind === 'guided'} disabled={!session.isAdmin} onclick={() => setMethod(o.key, 'guided')}>Guided</button>
								<button type="button" aria-pressed={m.kind === 'none'} disabled={!session.isAdmin} onclick={() => setMethod(o.key, 'none')}>Off</button>
							</div>
						</div>
						{#if m.kind === 'automatic'}
							<p class="xs muted">Testlab copies <span class="mono">{m.installer}</span> into the machine and runs this silently:</p>
							<div class="cmdbox">
								<div class="cmdbox-head"><span>Silent-install command</span></div>
								<pre class="cmd">{m.command || '(not set)'}</pre>
							</div>
						{:else if m.kind === 'guided'}
							{#if m.steps.length === 0}
								<p class="sm" style="color:var(--status-busy-text)">{o.key === 'chrome_os' ? NO_GUIDED_STEPS.chrome_os : NO_GUIDED_STEPS.other}</p>
							{:else}
								<ol class="steps sm">{#each m.steps as s, i (i)}<li>{s}</li>{/each}</ol>
							{/if}
							<p class="xs muted">Teammates see these steps as a checklist on the machine’s Agent tab. When every step is ticked, Testlab records the agent as installed.</p>
							{#if session.isAdmin}
								<label class="sr-only" for="steps-{o.key}">Steps for {o.name}, one per line</label>
								<textarea
									id="steps-{o.key}"
									class="input"
									rows="3"
									placeholder="One step per line"
									value={m.steps.join('\n')}
									onchange={(e) => (m.steps = e.currentTarget.value.split('\n').map((x) => x.trim()).filter(Boolean))}
								></textarea>
							{/if}
						{:else}
							<p class="xs muted">{methodLabel(m)}: the wizard says the agent isn’t supported on {o.name} yet.</p>
						{/if}
					</div>
				{/each}
			</fieldset>

			{#if session.isAdmin}
				<div class="row" style="justify-content:space-between;border-top:1px solid var(--border);padding-top:14px">
					<span class="xs muted">{cur.usedBy ? `In use by ${cur.usedBy === 1 ? '1 machine' : `${cur.usedBy} machines`}, so it can’t be deleted.` : ''}</span>
					<Tip text={LATER}><button type="button" class="btn btn-pri" disabled>Save profile</button></Tip>
				</div>
			{/if}
		</section>
	</div>
</div>

<style>
	.method {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.steps {
		list-style: decimal;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
	.codehelp summary {
		cursor: pointer;
		font-weight: 600;
	}
	.md :global(ul),
	.md :global(ol) {
		padding-left: 20px;
		margin: 6px 0;
	}
	.md :global(ul) {
		list-style: disc;
	}
	.md :global(ol) {
		list-style: decimal;
	}
	.md :global(p) {
		margin: 6px 0;
	}
	.md :global(code) {
		font-family: var(--font-mono);
		font-size: 0.92em;
		padding: 1px 5px;
		border-radius: 4px;
		background: color-mix(in srgb, var(--foreground) 8%, transparent);
	}
</style>
