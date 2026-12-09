<script lang="ts">
	// Agent profiles (WP-11, ADR-0002 #5, #6, #12, #13). Admins create and edit profiles: tenant,
	// registration code (hidden; Show is audited), optional device group / proxy, and per system
	// an install method: automatic (download the latest installer from ControlUp, or an uploaded
	// one, + silent-install command), guided (admin-written steps) or off.
	// Members see the names and which systems each profile covers.
	import { useQueryClient } from '@tanstack/svelte-query';
	import { tick, untrack } from 'svelte';
	import { agentApi, uploadInstaller } from '#lib/api/agent.js';
	import { joinSentences, toUiError, type UiError } from '#lib/api/errors.js';
	import type { AgentMethod } from '#lib/api/types/AgentMethod.js';
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { attempt } from '#lib/data/actions.js';
	import { agentKeys, agentProfilesQuery } from '#lib/data/agent.svelte.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import {
		AGENT_OSES,
		COMMAND_PLACEHOLDERS,
		DEFAULT_CODE_HELP,
		DEFAULT_DOWNLOAD_URLS,
		DEFAULT_COMMANDS,
		SOURCE_LABELS,
		MASKED_CODE,
		draftOf,
		draftProblem,
		fileSize,
		methodInput,
		methodLabel,
		missingFields,
		missingText,
		moveItem,
		newDraft,
		noStepsText,
		shortSha,
		type ProfileDraft
	} from '#lib/domain/agent.js';
	import { dateTime, plural, utcTitle } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import SettingText from '#lib/ui/SettingText.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	const session = getSession();
	const qc = useQueryClient();
	const profiles = agentProfilesQuery();
	const list = $derived(profiles.data ?? []);

	// ---- Which profile the editor shows ('new' = a profile not saved yet) ----
	let selId = $state<string | null>(null);
	const cur = $derived(selId === 'new' ? undefined : (list.find((p) => p.id === selId) ?? list[0]));
	const isNew = $derived(selId === 'new');
	const editKey = $derived(isNew ? 'new' : (cur?.id ?? ''));

	let draft = $state<ProfileDraft>(newDraft());
	let draftFor = $state('');
	let revealed = $state<string | null>(null);
	let codeEdit = $state(false);
	let preview = $state<Partial<Record<OsFamily, boolean>>>({});
	// Reset the editor whenever it switches to another profile. The revealed code never outlives that.
	$effect(() => {
		const key = editKey;
		untrack(() => {
			if (key === draftFor) return;
			draft = key === 'new' || !cur ? newDraft() : draftOf(cur);
			draftFor = key;
			saveError = null;
			revealed = null;
			codeEdit = false;
			preview = {};
		});
	});

	const baseline = $derived(isNew ? newDraft() : cur ? draftOf(cur) : newDraft());
	const dirty = $derived(JSON.stringify(draft) !== JSON.stringify(baseline));
	const problem = $derived(draftProblem(draft, isNew));
	// Create stays disabled until these are filled in; say which (WP-27).
	const missing = $derived(missingText(missingFields(draft, isNew)));

	// ---- Save errors: on the field they're about (labd names it), else above Save ----
	/** Input id for a field labd names (`tenant`, `windows.command`, ...). */
	function inputId(field: string): string | undefined {
		const [a = '', b] = field.split('.');
		if (b)
			return b === 'command'
				? `cmd-${a}`
				: b === 'download_url'
					? `dl-${a}`
					: b === 'steps'
						? `step-${a}-0`
						: undefined;
		return (
			{
				name: 'pname',
				tenant: 'ptenant',
				code: 'pcode',
				group: 'pgroup',
				proxy: 'pproxy',
				proxy_test_ip: 'pproxyip'
			} as Record<string, string>
		)[a];
	}
	/** The draft's current value of a field, to tell when it has been edited since the error. */
	function valueOf(field: string): string {
		const [a = '', b] = field.split('.');
		if (b) {
			const m = (draft.methods as unknown as Record<string, Record<string, unknown>>)[a];
			return JSON.stringify(m?.[b] ?? null);
		}
		return JSON.stringify((draft as unknown as Record<string, unknown>)[a] ?? null);
	}
	let saveError = $state<{ ui: UiError; raw: unknown; value: string } | null>(null);
	/** Inline error for `field`, until that field is edited. */
	function fieldError(field: string): string {
		const e = saveError;
		if (!e || e.ui.field !== field || !inputId(field) || valueOf(field) !== e.value) return '';
		return joinSentences(e.ui.detail, e.ui.hint);
	}
	/** Shown above Save: an error about no field this page can point at. */
	const formError = $derived(
		saveError && !(saveError.ui.field && inputId(saveError.ui.field)) ? saveError.raw : null
	);

	let pendingPick = $state<string | null>(null);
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

	function setMethod(os: OsFamily, method: AgentMethod) {
		const m = draft.methods[os];
		m.method = method;
		if (method === 'automatic' && !m.command.trim()) m.command = DEFAULT_COMMANDS[os];
	}

	// ---- Save / delete ----
	let saving = $state(false);
	function putInCache(p: AgentProfile) {
		qc.setQueryData<AgentProfile[]>(agentKeys.profiles, (old) =>
			old?.some((x) => x.id === p.id)
				? old.map((x) => (x.id === p.id ? p : x))
				: [...(old ?? []), p]
		);
	}
	async function save() {
		if (problem || saving) return;
		saving = true;
		const d = draft;
		const methods = {
			windows: methodInput(d.methods.windows),
			linux: methodInput(d.methods.linux),
			mac_os: methodInput(d.methods.mac_os)
		};
		const base = {
			name: d.name.trim(),
			tenant: d.tenant.trim(),
			group: d.group.trim(),
			proxy: d.proxy.trim(),
			proxy_test_ip: d.proxy_test_ip.trim(),
			...methods
		};
		const editing = cur;
		saveError = null;
		let saved: AgentProfile;
		try {
			saved =
				isNew || !editing
					? await agentApi.createProfile({ ...base, code: d.code.trim() })
					: await agentApi.updateProfile(editing.id, {
							...base,
							...(d.code.trim() ? { code: d.code.trim() } : {})
						});
		} catch (e) {
			// Shown on the form (the field, or above Save), not as a toast over the Save button.
			const ui = toUiError(
				e,
				isNew ? 'Couldn’t create the profile' : `Couldn’t save “${d.name.trim()}”`
			);
			saveError = { ui, raw: e, value: ui.field ? valueOf(ui.field) : '' };
			saving = false;
			const id = ui.field ? inputId(ui.field) : undefined;
			await tick();
			if (id) document.getElementById(id)?.focus();
			else document.getElementById('prof-save-error')?.scrollIntoView({ block: 'nearest' });
			return;
		}
		saving = false;
		putInCache(saved);
		draft = draftOf(saved);
		draftFor = saved.id;
		selId = saved.id;
		codeEdit = false;
		revealed = null;
		toasts.success(`Profile “${saved.name}” saved`, 'Applies to new installs.');
	}

	let deleteOpen = $state(false);
	async function remove() {
		const p = cur;
		deleteOpen = false;
		if (!p) return;
		try {
			await agentApi.deleteProfile(p.id);
		} catch (e) {
			const u = toUiError(e, `Couldn’t delete “${p.name}”`);
			toasts.error(u.title, u.detail, u.hint);
			return;
		}
		qc.setQueryData<AgentProfile[]>(agentKeys.profiles, (old) => old?.filter((x) => x.id !== p.id));
		void qc.invalidateQueries({ queryKey: agentKeys.profiles });
		selId = null;
		toasts.success(`Profile “${p.name}” deleted`);
	}

	// ---- Registration code ----
	let revealing = $state(false);
	async function toggleReveal() {
		if (revealed !== null) {
			revealed = null;
			return;
		}
		const p = cur;
		if (!p) return;
		revealing = true;
		const r = await attempt(() => agentApi.revealCode(p.id), 'Couldn’t show the code');
		revealing = false;
		if (r && cur?.id === p.id) revealed = r.code;
	}
	async function copyCode() {
		if (revealed === null) return;
		try {
			await navigator.clipboard.writeText(revealed);
			toasts.success('Code copied');
		} catch {
			toasts.error(
				'Couldn’t copy the code',
				'The browser didn’t allow it.',
				'Select the code and copy it manually.'
			);
		}
	}

	// ---- Installer upload (straight away, separate from Save) ----
	let uploads = $state<Partial<Record<OsFamily, number>>>({});
	async function upload(os: OsFamily, input: HTMLInputElement) {
		const file = input.files?.[0];
		input.value = '';
		const p = cur;
		if (!file || !p) return;
		uploads[os] = 0;
		try {
			const saved = await uploadInstaller(p.id, os, file, (f) => (uploads[os] = f));
			putInCache(saved);
			toasts.success(`${file.name} uploaded`, 'Applies to new installs with this profile.');
		} catch (e) {
			const u = toUiError(e, `Couldn’t upload ${file.name}`);
			toasts.error(u.title, u.detail, u.hint);
		} finally {
			delete uploads[os];
		}
	}

	// ---- "Download latest" (straight away; uses the saved download address) ----
	let downloading = $state<Partial<Record<OsFamily, boolean>>>({});
	async function downloadNow(os: OsFamily, name: string) {
		const p = cur;
		if (!p) return;
		downloading[os] = true;
		const saved = await attempt(
			() => agentApi.downloadInstaller(p.id, os),
			`Couldn’t download the ${name} installer`
		);
		delete downloading[os];
		if (!saved) return;
		putInCache(saved);
		const f = saved.methods[os].installer;
		toasts.success(
			`Downloaded ${f?.file_name ?? 'the installer'}`,
			f ? `${fileSize(f.size_bytes)}, SHA-256 ${shortSha(f.sha256)}…` : undefined
		);
	}

	const ACCEPT: Record<OsFamily, string> = {
		windows: '.msi,.exe',
		linux: '.sh,.deb,.rpm',
		mac_os: '.pkg'
	};
	const tileLine = (p: AgentProfile) =>
		AGENT_OSES.filter((o) => p.methods[o.key].method !== 'off')
			.map((o) => o.name)
			.join(', ') || 'No systems yet';
</script>

{#snippet fieldHelp(field: string, id: string, help: string)}
	{#if fieldError(field)}
		<span {id} class="help err" role="alert">{fieldError(field)}</span>
	{:else}
		<span {id} class="help">{help}</span>
	{/if}
{/snippet}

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
		{#if list.length === 0}
			<p class="muted">
				No agent profiles yet. Machines are created without the agent until an admin adds one.
			</p>
		{:else}
			<ul
				class="stack"
				style="gap:10px;max-width:720px;list-style:none;padding:0;margin:0"
				aria-label="Profiles"
			>
				{#each list as p (p.id)}
					<li class="card pad stack" style="gap:8px">
						<span style="font-weight:600;font-size:15px">{p.name}</span>
						<span class="row" style="gap:6px">
							{#each AGENT_OSES as o (o.key)}
								<span class="chip {p.methods[o.key].method === 'off' ? '' : 'ok'}">
									{o.name}: {methodLabel(p.methods[o.key].method).toLowerCase()}
								</span>
							{/each}
						</span>
					</li>
				{/each}
			</ul>
			<p class="sm muted" style="margin-top:12px">
				Choose one when creating a machine or on its Agent tab.
			</p>
		{/if}
	{:else}
		<div class="split">
			<section
				aria-label="Profiles"
				class="stack"
				style="gap:10px;flex:1 1 280px;max-width:min(360px, 100%);min-width:0"
			>
				{#each list as p (p.id)}
					<button
						type="button"
						class="tile"
						aria-pressed={!isNew && p.id === cur?.id}
						onclick={() => pick(p.id)}
						style="gap:4px"
					>
						<span style="font-weight:600;font-size:15px">{p.name}</span>
						<span class="sm muted" style="overflow-wrap:anywhere">
							{p.tenant ? `${p.tenant}, ` : ''}{tileLine(p)}
						</span>
						<span class="xs muted">
							{p.machines ? `Used by ${plural(p.machines, 'machine')}` : 'Not used yet'}
						</span>
					</button>
				{:else}
					{#if !isNew}<p class="sm muted">
							No profiles yet. Create one to install the agent on new machines.
						</p>{/if}
				{/each}
				{#if isNew}
					<button type="button" class="tile" aria-pressed="true" style="gap:4px">
						<span style="font-weight:600;font-size:15px">
							{draft.name.trim() || 'New profile'}
						</span><span class="xs muted">Not saved yet</span>
					</button>
				{/if}
				<div class="note">
					<span>
						Changes apply to new installs only. To move an existing machine, use Reinstall on its
						Agent tab.
					</span>
				</div>
			</section>

			{#if isNew || cur}
				<section class="card pad grow stack" aria-labelledby="prof-t" style="gap:18px">
					<div class="row" style="justify-content:space-between;gap:12px">
						<h2 id="prof-t" class="sec-title">{isNew ? 'New profile' : `Edit “${cur?.name}”`}</h2>
						{#if cur && !isNew}<span class="xs muted" title={utcTitle(cur.updated_at)}>
								Changed {dateTime(cur.updated_at)}{cur.updated_by
									? ` by ${session.nameOf(cur.updated_by, cur.updated_by)}`
									: ''}
							</span>{/if}
					</div>
					<div
						style="display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:14px"
					>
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
					<div
						style="display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:14px"
					>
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
							/>{@render fieldHelp(
								'group',
								'pgroup-help',
								'GROUP=. Can’t be changed later on Linux.'
							)}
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
							/>{@render fieldHelp(
								'proxy_test_ip',
								'pproxyip-help',
								'Linux only (-x). Requires a proxy.'
							)}
						</div>
					</div>

					<div class="field">
						<label class="label" for="pcode">Registration code</label>
						{#if isNew || codeEdit}
							<div class="row">
								<input
									id="pcode"
									class="input mono"
									type="text"
									bind:value={draft.code}
									placeholder="Paste the registration code"
									spellcheck="false"
									autocomplete="off"
									aria-describedby="pcode-help"
									aria-invalid={!!fieldError('code') || undefined}
									style="flex:1 1 260px"
								/>
								{#if codeEdit}<button
										type="button"
										class="btn btn-gh"
										onclick={() => ((codeEdit = false), (draft.code = ''))}
									>
										Keep the current code
									</button>{/if}
							</div>
							{@render fieldHelp(
								'code',
								'pcode-help',
								`${isNew ? 'From the ControlUp console.' : 'Replaces the stored code on save.'} Stored encrypted; only admins can show it.`
							)}
						{:else if cur}
							<div class="row">
								<!-- Never a password input: hidden is read-only masked text; Show swaps in the real value. -->
								<input
									id="pcode"
									class="input mono"
									type="text"
									readonly
									value={revealed ?? (cur.code_set ? MASKED_CODE : 'No code stored')}
									aria-label={revealed !== null ? 'Registration code' : 'Registration code, hidden'}
									aria-describedby="pcode-help"
									spellcheck="false"
									autocomplete="off"
									style="flex:1 1 260px;letter-spacing:0.04em;{revealed === null
										? 'color:var(--muted-foreground)'
										: ''}"
								/>
								{#if cur.code_set}
									<button
										type="button"
										class="btn btn-sec"
										aria-pressed={revealed !== null}
										disabled={revealing}
										onclick={toggleReveal}
									>
										<Icon name="eye" />{revealed !== null
											? 'Hide'
											: revealing
												? 'Showing…'
												: 'Show'}
									</button>
									{#if revealed !== null}<button
											type="button"
											class="btn btn-gh"
											onclick={copyCode}
										>
											Copy
										</button>{/if}
								{/if}
								<button
									type="button"
									class="btn btn-gh"
									onclick={() => ((codeEdit = true), (revealed = null))}
								>
									Change code
								</button>
							</div>
							<span id="pcode-help" class="help">
								{revealed !== null
									? 'Visible to you until you leave this page. Recorded in the audit log.'
									: 'Hidden. Showing it is recorded in the audit log.'}
							</span>
						{/if}
					</div>

					<details class="codehelp">
						<summary>Where do I find the registration code?</summary>
						<div style="margin-top:8px">
							<SettingText
								key="agent_code_help"
								fallback={DEFAULT_CODE_HELP}
								canEdit
								label="Help text"
							/>
						</div>
					</details>

					<fieldset class="stack" style="gap:12px;border:0;padding:0;margin:0">
						<legend class="label" style="margin-bottom:8px">Install method per OS</legend>
						{#each AGENT_OSES as o (o.key)}
							{@const m = draft.methods[o.key]}
							{@const installer = cur && !isNew ? cur.methods[o.key].installer : null}
							<div class="method">
								<div class="row" style="gap:10px;justify-content:space-between">
									<span class="row" style="gap:10px">
										<OsIcon kind={o.kind} size="sm" /><span style="font-weight:600">{o.name}</span>
									</span>
									<div class="seg" role="group" aria-label="Install method for {o.name}">
										<button
											type="button"
											aria-pressed={m.method === 'automatic'}
											onclick={() => setMethod(o.key, 'automatic')}
										>
											Automatic
										</button>
										<button
											type="button"
											aria-pressed={m.method === 'guided'}
											onclick={() => setMethod(o.key, 'guided')}
										>
											Guided
										</button>
										<button
											type="button"
											aria-pressed={m.method === 'off'}
											onclick={() => setMethod(o.key, 'off')}
										>
											Off
										</button>
									</div>
								</div>

								{#if m.method === 'automatic'}
									<div class="stack" style="gap:6px">
										<span class="label">Installer <span class="opt">({o.format})</span></span>
										{#if DEFAULT_DOWNLOAD_URLS[o.key] || m.source === 'download'}
											<div
												class="seg wrap"
												role="group"
												aria-label="Where the {o.name} installer comes from"
											>
												<button
													type="button"
													aria-pressed={m.source === 'download'}
													onclick={() => (
														(m.source = 'download'),
														m.download_url || (m.download_url = DEFAULT_DOWNLOAD_URLS[o.key])
													)}
												>
													{SOURCE_LABELS.download}
												</button>
												<button
													type="button"
													aria-pressed={m.source === 'upload'}
													onclick={() => (m.source = 'upload')}
												>
													{SOURCE_LABELS.upload}
												</button>
											</div>
										{/if}
										{#if m.source === 'download'}
											<div class="field">
												<label class="label" for="dl-{o.key}">Download address</label>
												<input
													id="dl-{o.key}"
													class="input mono"
													bind:value={m.download_url}
													spellcheck="false"
													aria-invalid={!!fieldError(`${o.key}.download_url`) || undefined}
													aria-describedby="dl-{o.key}-help"
												/>
												{@render fieldHelp(
													`${o.key}.download_url`,
													`dl-${o.key}-help`,
													`Latest version, checked to be ${o.format === '.msi' ? 'an MSI' : 'the right file type'} and cached for a day.`
												)}
											</div>
										{/if}
										{#if isNew}
											<p class="sm muted">
												{m.source === 'download'
													? 'Downloaded on first install.'
													: 'Create the profile, then upload the installer.'}
											</p>
										{:else if m.source === 'download'}
											<div class="row" style="gap:12px;justify-content:space-between">
												{#if installer}
													<div class="stack" style="gap:2px;min-width:0">
														<span class="mono sm" style="font-weight:600;overflow-wrap:anywhere">
															{installer.file_name}
														</span>
														<span class="xs muted">
															{fileSize(installer.size_bytes)}, SHA-256
															<span class="mono" title={installer.sha256}>
																{shortSha(installer.sha256)}…
															</span>, {installer.source_url ? 'downloaded' : 'uploaded'}
															{dateTime(installer.uploaded_at)}
														</span>
													</div>
												{:else}
													<span class="xs muted">
														Not downloaded yet; fetched on first install.
													</span>
												{/if}
												{#if dirty}
													<Tip text="Save the profile first">
														<button type="button" class="btn btn-sm btn-sec" disabled>
															<Icon name="download" size={15} />Download now
														</button>
													</Tip>
												{:else}
													<button
														type="button"
														class="btn btn-sm btn-sec"
														disabled={!!downloading[o.key]}
														onclick={() => void downloadNow(o.key, o.name)}
													>
														<Icon name="download" size={15} />{downloading[o.key]
															? 'Downloading…'
															: 'Download now'}
													</button>
												{/if}
											</div>
										{:else}
											<div class="row" style="gap:12px;justify-content:space-between">
												{#if installer}
													<div class="stack" style="gap:2px;min-width:0">
														<span class="mono sm" style="font-weight:600;overflow-wrap:anywhere">
															{installer.file_name}
														</span>
														<span class="xs muted">
															{fileSize(installer.size_bytes)}, SHA-256
															<span class="mono" title={installer.sha256}>
																{shortSha(installer.sha256)}…
															</span>, uploaded {dateTime(installer.uploaded_at)} by {session.nameOf(
																installer.uploaded_by,
																installer.uploaded_by
															)}
														</span>
													</div>
												{:else}
													<span class="badge s-pause">
														<StatusShape shape="triangle" />Installer needed
													</span>
												{/if}
												<label
													class="btn btn-sm {installer ? 'btn-gh' : 'btn-sec'}"
													class:disabled={uploads[o.key] !== undefined}
												>
													<Icon name="upload" size={15} />{installer
														? 'Replace'
														: 'Upload installer'}
													<input
														type="file"
														class="sr-only"
														accept={ACCEPT[o.key] || undefined}
														disabled={uploads[o.key] !== undefined}
														onchange={(e) => void upload(o.key, e.currentTarget)}
													/>
												</label>
											</div>
											{#if uploads[o.key] !== undefined}
												<div class="stack" style="gap:4px" role="status">
													<span class="xs muted">
														Uploading… {Math.round((uploads[o.key] ?? 0) * 100)}%
													</span>
													<Progress
														value={uploads[o.key]}
														label="Uploading the {o.name} installer"
														size="hair"
													/>
												</div>
											{/if}
										{/if}
									</div>
									<div class="field">
										<label class="label" for="cmd-{o.key}">Silent-install command</label>
										<textarea
											id="cmd-{o.key}"
											class="input mono"
											rows="2"
											spellcheck="false"
											bind:value={m.command}
											aria-describedby="{fieldError(`${o.key}.command`)
												? `cmd-${o.key}-err `
												: ''}cmd-{o.key}-help"
											aria-invalid={!!fieldError(`${o.key}.command`) || undefined}></textarea>
										{#if fieldError(`${o.key}.command`)}<span
												id="cmd-{o.key}-err"
												class="help err"
												role="alert"
											>
												{fieldError(`${o.key}.command`)}
											</span>{/if}
										<span id="cmd-{o.key}-help" class="help" style="display:block">
											Runs inside the machine after the installer is copied in. Placeholders:
											{#each COMMAND_PLACEHOLDERS as [ph, what], i (ph)}<code class="mono">
													{ph}
												</code>
												{what}{i < COMMAND_PLACEHOLDERS.length - 1 ? '; ' : '.'}{/each}
										</span>
									</div>
								{:else if m.method === 'guided'}
									<div class="row" style="justify-content:space-between">
										<span class="xs muted" style="flex:1 1 260px">
											Shown as a checklist on the machine’s Agent tab. The agent is marked installed
											when every step is ticked.
										</span>
										<div class="seg" role="group" aria-label="Edit or preview the {o.name} steps">
											<button
												type="button"
												aria-pressed={!preview[o.key]}
												onclick={() => (preview[o.key] = false)}
											>
												Write
											</button>
											<button
												type="button"
												aria-pressed={!!preview[o.key]}
												onclick={() => (preview[o.key] = true)}
											>
												Preview
											</button>
										</div>
									</div>
									{#if preview[o.key]}
										{#if m.steps.filter((s) => s.trim()).length === 0}
											<p class="sm" style="color:var(--status-busy-text)">
												{noStepsText('editor')}
											</p>
										{:else}
											<ol class="steps">
												{#each m.steps.filter((s) => s.trim()) as s, i (i)}<li>
														<Markdown text={s} />
													</li>{/each}
											</ol>
										{/if}
									{:else}
										<ol class="stack" style="gap:8px;list-style:none;padding:0;margin:0">
											{#each m.steps as _, i (i)}
												<li class="step-row">
													<label
														class="xs muted"
														for="step-{o.key}-{i}"
														style="padding-top:8px;min-width:48px"
													>
														Step {i + 1}
													</label>
													<textarea
														id="step-{o.key}-{i}"
														class="input"
														rows="2"
														bind:value={m.steps[i]}
														placeholder="What to do, in Markdown"
														aria-invalid={(i === 0 && !!fieldError(`${o.key}.steps`)) || undefined}
														aria-describedby={i === 0 && fieldError(`${o.key}.steps`)
															? `steps-${o.key}-err`
															: undefined}></textarea>
													<span class="stack" style="gap:2px">
														<button
															type="button"
															class="btn btn-gh btn-sm btn-icon"
															aria-label="Move step {i + 1} up"
															disabled={i === 0}
															onclick={() => (m.steps = moveItem(m.steps, i, -1))}
														>
															↑
														</button>
														<button
															type="button"
															class="btn btn-gh btn-sm btn-icon"
															aria-label="Move step {i + 1} down"
															disabled={i === m.steps.length - 1}
															onclick={() => (m.steps = moveItem(m.steps, i, 1))}
														>
															↓
														</button>
													</span>
													<button
														type="button"
														class="btn btn-gh btn-sm btn-icon"
														aria-label="Remove step {i + 1}"
														onclick={() => (m.steps = m.steps.filter((_, j) => j !== i))}
													>
														<Icon name="x" size={15} />
													</button>
												</li>
											{/each}
										</ol>
										{#if fieldError(`${o.key}.steps`)}<span
												id="steps-{o.key}-err"
												class="help err"
												role="alert"
											>
												{fieldError(`${o.key}.steps`)}
											</span>{/if}
										{#if m.steps.length === 0}<p class="sm" style="color:var(--status-busy-text)">
												{noStepsText('editor')}
											</p>{/if}
										<div>
											<button
												type="button"
												class="btn btn-sec btn-sm"
												onclick={() => (m.steps = [...m.steps, ''])}
											>
												<Icon name="plus" size={15} />Add step
											</button>
										</div>
										<span class="help">
											Markdown: **bold**, *italic*, `code`, [links](https://…), and lists starting
											with “- ”.
										</span>
									{/if}
								{:else}
									<p class="xs muted">
										Off: the wizard says this profile doesn’t install the agent on {o.name}.
									</p>
								{/if}
							</div>
						{/each}
					</fieldset>

					{#if formError}<div id="prof-save-error">
							<ErrorNote error={formError} context={saveError?.ui.title} />
						</div>{/if}
					<div
						class="row"
						style="justify-content:space-between;border-top:1px solid var(--border);padding-top:14px;gap:12px"
					>
						<div class="row" style="gap:10px">
							{#if cur && !isNew}
								{#if cur.machines > 0}
									<Tip
										text="Used by {plural(
											cur.machines,
											'machine'
										)}. Move them to another profile first."
									>
										<button type="button" class="btn btn-red" disabled>Delete profile</button>
									</Tip>
								{:else}
									<button type="button" class="btn btn-red" onclick={() => (deleteOpen = true)}>
										Delete profile
									</button>
								{/if}
							{:else}
								<button
									type="button"
									class="btn btn-gh"
									onclick={() => ((selId = null), (draftFor = ''))}
								>
									Cancel
								</button>
							{/if}
						</div>
						<div class="row" style="gap:10px">
							{#if isNew && missing}<span class="xs muted" role="status" id="prof-missing">
									{missing}
								</span>{:else if dirty && problem}<span
									class="xs"
									style="color:var(--status-error-text)"
									role="status"
								>
									{problem}
								</span>{:else if dirty}<span class="xs muted">Unsaved changes</span>{/if}
							{#if !isNew && dirty}<button
									type="button"
									class="btn btn-gh"
									onclick={() => (draft = isNew || !cur ? newDraft() : draftOf(cur))}
								>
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
			{/if}
		</div>
	{/if}
</div>

{#if cur && !isNew}
	<Dialog
		bind:open={deleteOpen}
		alert
		title="Delete “{cur.name}”?"
		description="Its tenant, registration code, installers and steps are permanently removed. Existing agents keep running."
	>
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (deleteOpen = false)}>Keep it</button>
			<button type="button" class="btn btn-des" onclick={() => void remove()}>
				Delete profile
			</button>
		{/snippet}
	</Dialog>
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

<style>
	.method {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.steps {
		list-style: decimal;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 6px;
		margin: 0;
	}
	.step-row {
		display: flex;
		gap: 8px;
		align-items: flex-start;
	}
	.step-row textarea {
		flex: 1 1 auto;
		min-width: 0;
	}
	.codehelp summary {
		cursor: pointer;
		font-weight: 600;
		font-size: 13px;
	}
	.codehelp {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
	}
	label.disabled {
		opacity: 0.5;
		pointer-events: none;
	}
</style>
