<script lang="ts">
	// Admin editor for creating or modifying an agent profile: tenant details, registration
	// code, per-OS install methods, and save/delete controls.
	import { tick } from 'svelte';
	import { joinSentences, toUiError, type UiError } from '#lib/api/errors.js';
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { createAgentProfile, updateAgentProfile } from '#lib/data/agent-actions.js';
	import {
		AGENT_OSES,
		draftProblem,
		methodInput,
		missingFields,
		missingText,
		type ProfileDraft
	} from '#lib/domain/agent.js';
	import { dateTime, plural, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import OsMethodCard from './OsMethodCard.svelte';
	import RegistrationCodeField from './RegistrationCodeField.svelte';
	import { draftFieldValue, fieldInputId } from './draft-fields.js';

	let {
		cur,
		isNew,
		draft = $bindable(),
		dirty,
		nameOf,
		onsaved,
		onreset,
		oncancelNew,
		onrequestDelete
	}: {
		cur: AgentProfile | undefined;
		isNew: boolean;
		draft: ProfileDraft;
		dirty: boolean;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
		onsaved: (saved: AgentProfile) => void;
		onreset: () => void;
		oncancelNew: () => void;
		onrequestDelete: () => void;
	} = $props();

	let revealed = $state<string | null>(null);
	let codeEdit = $state(false);
	let saving = $state(false);
	let preview = $state<Record<OsFamily, boolean>>({ windows: false, linux: false, mac_os: false });
	let saveError = $state<{ ui: UiError; raw: unknown; value: string } | null>(null);

	// Reset editor-local ephemeral state whenever the selected profile changes.
	const editKey = $derived(isNew ? 'new' : (cur?.id ?? ''));
	$effect(() => {
		void editKey;
		saveError = null;
		revealed = null;
		codeEdit = false;
		preview = { windows: false, linux: false, mac_os: false };
	});

	const problem = $derived(draftProblem(draft, isNew));
	const missing = $derived(missingText(missingFields(draft, isNew)));

	function fieldError(field: string): string {
		const e = saveError;
		if (!e || e.ui.field !== field || !fieldInputId(field)) return '';
		if (draftFieldValue(draft, field) !== e.value) return '';
		return joinSentences(e.ui.detail, e.ui.hint);
	}

	const formError = $derived(
		saveError && !(saveError.ui.field && fieldInputId(saveError.ui.field)) ? saveError.raw : null
	);

	async function save() {
		if (problem || saving) return;
		saving = true;
		const d = draft;
		const base = {
			name: d.name.trim(),
			tenant: d.tenant.trim(),
			group: d.group.trim(),
			proxy: d.proxy.trim(),
			proxy_test_ip: d.proxy_test_ip.trim(),
			windows: methodInput(d.methods.windows),
			linux: methodInput(d.methods.linux),
			mac_os: methodInput(d.methods.mac_os)
		};
		const editing = cur;
		saveError = null;
		let saved: AgentProfile;
		try {
			saved =
				isNew || !editing
					? await createAgentProfile({ ...base, code: d.code.trim() })
					: await updateAgentProfile(editing.id, {
							...base,
							...(d.code.trim() ? { code: d.code.trim() } : {})
						});
		} catch (e) {
			const ui = toUiError(
				e,
				isNew ? 'Couldn’t create the profile' : `Couldn’t save “${d.name.trim()}”`
			);
			saveError = { ui, raw: e, value: ui.field ? draftFieldValue(draft, ui.field) : '' };
			saving = false;
			const id = ui.field ? fieldInputId(ui.field) : undefined;
			await tick();
			if (id) document.getElementById(id)?.focus();
			else document.getElementById('prof-save-error')?.scrollIntoView({ block: 'nearest' });
			return;
		}
		saving = false;
		codeEdit = false;
		revealed = null;
		onsaved(saved);
	}
</script>

{#snippet fieldHelp(field: string, id: string, help: string)}
	{#if fieldError(field)}
		<span {id} class="help err" role="alert">{fieldError(field)}</span>
	{:else}
		<span {id} class="help">{help}</span>
	{/if}
{/snippet}

<section class="card pad grow stack g-18" aria-labelledby="prof-t">
	<div class="row between">
		<h2 id="prof-t" class="sec-title">{isNew ? 'New profile' : `Edit “${cur?.name}”`}</h2>
		{#if cur && !isNew}<span class="xs muted" title={utcTitle(cur.updated_at)}>
				Changed {dateTime(cur.updated_at)}{cur.updated_by
					? ` by ${nameOf(cur.updated_by, cur.updated_by)}`
					: ''}
			</span>{/if}
	</div>

	<div class="grid-primary">
		<div class="field">
			<label class="label" for="pname">Profile name</label><input
				id="pname"
				class="input"
				bind:value={draft.name}
				maxlength="64"
				aria-invalid={!!fieldError('name') || undefined}
				aria-describedby="pname-help"
			/>{@render fieldHelp('name', 'pname-help', 'Shown when creating a machine.')}
		</div>
		<div class="field">
			<label class="label" for="ptenant">Tenant</label><input
				id="ptenant"
				class="input"
				bind:value={draft.tenant}
				maxlength="120"
				aria-invalid={!!fieldError('tenant') || undefined}
				aria-describedby="ptenant-help"
			/>{@render fieldHelp('tenant', 'ptenant-help', 'From the ControlUp console.')}
		</div>
	</div>

	<div class="grid-secondary">
		<div class="field">
			<label class="label" for="pgroup">
				Device group <span class="opt">(optional)</span>
			</label><input
				id="pgroup"
				class="input"
				bind:value={draft.group}
				maxlength="128"
				aria-invalid={!!fieldError('group') || undefined}
				aria-describedby="pgroup-help"
			/>{@render fieldHelp('group', 'pgroup-help', 'GROUP=. Can’t be changed later on Linux.')}
		</div>
		<div class="field">
			<label class="label" for="pproxy">
				Proxy <span class="opt">(optional)</span>
			</label><input
				id="pproxy"
				class="input mono"
				bind:value={draft.proxy}
				placeholder="proxy.example.com:8080"
				spellcheck="false"
				aria-invalid={!!fieldError('proxy') || undefined}
				aria-describedby="pproxy-help"
			/>{@render fieldHelp('proxy', 'pproxy-help', 'host:port (PROXY=).')}
		</div>
		<div class="field">
			<label class="label" for="pproxyip">
				Proxy test IP <span class="opt">(Linux, optional)</span>
			</label><input
				id="pproxyip"
				class="input mono"
				bind:value={draft.proxy_test_ip}
				placeholder="192.0.2.10"
				spellcheck="false"
				aria-invalid={!!fieldError('proxy_test_ip') || undefined}
				aria-describedby="pproxyip-help"
			/>{@render fieldHelp('proxy_test_ip', 'pproxyip-help', 'Linux only (-x). Requires a proxy.')}
		</div>
	</div>

	<RegistrationCodeField
		{cur}
		{isNew}
		bind:code={draft.code}
		bind:codeEdit
		bind:revealed
		codeError={fieldError('code')}
	/>

	<fieldset class="stack g-12 methods-fieldset">
		<legend class="label methods-legend">Install method per OS</legend>
		{#each AGENT_OSES as o (o.key)}
			<OsMethodCard
				profileId={cur && !isNew ? cur.id : undefined}
				osKey={o.key}
				osName={o.name}
				osKind={o.kind}
				osFormat={o.format}
				bind:methodDraft={draft.methods[o.key]}
				bind:preview={preview[o.key]}
				installer={cur && !isNew ? cur.methods[o.key].installer : null}
				{isNew}
				{dirty}
				{fieldError}
				{nameOf}
			/>
		{/each}
	</fieldset>

	{#if formError}<div id="prof-save-error">
			<ErrorNote error={formError} context={saveError?.ui.title} />
		</div>{/if}

	<div class="row between footer-bar">
		<div class="row g-10">
			{#if cur && !isNew}
				{#if cur.machines > 0}
					<Tip
						text="Used by {plural(cur.machines, 'machine')}. Move them to another profile first."
					>
						<button type="button" class="btn btn-red" disabled>Delete profile</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-red" onclick={onrequestDelete}>
						Delete profile
					</button>
				{/if}
			{:else}
				<button type="button" class="btn btn-gh" onclick={oncancelNew}>Cancel</button>
			{/if}
		</div>
		<div class="row g-10">
			{#if isNew && missing}<span class="xs muted" role="status" id="prof-missing">
					{missing}
				</span>{:else if dirty && problem}<span class="xs err-text" role="status">
					{problem}
				</span>{:else if dirty}<span class="xs muted">Unsaved changes</span>{/if}
			{#if !isNew && dirty}<button type="button" class="btn btn-gh" onclick={onreset}>
					Undo changes
				</button>{/if}
			<button
				type="button"
				class="btn btn-pri"
				disabled={!dirty || !!problem || saving}
				aria-describedby={isNew && missing ? 'prof-missing' : undefined}
				onclick={save}
			>
				{saving ? 'Saving…' : isNew ? 'Create profile' : 'Save profile'}
			</button>
		</div>
	</div>
</section>

<style>
	.grid-primary {
		display: grid;
		grid-template-columns: minmax(200px, 1fr) minmax(280px, 2fr);
		gap: 14px;
	}
	@media (max-width: 640px) {
		.grid-primary {
			grid-template-columns: 1fr;
		}
	}
	.grid-secondary {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
		gap: 14px;
	}
	.methods-fieldset {
		border: 0;
		padding: 0;
		margin: 0;
	}
	.methods-legend {
		margin-bottom: 8px;
	}
	.footer-bar {
		border-top: 1px solid var(--border);
		padding-top: 14px;
	}
</style>
