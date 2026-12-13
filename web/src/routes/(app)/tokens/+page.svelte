<script lang="ts">
	// Scoped Bearer API tokens for labctl and MCP clients (GET/POST /api/tokens, DELETE /api/tokens/{id}).
	// The plaintext secret is returned once on creation and held only in local component state until dismissed.
	import { api } from '#lib/api/client.js';
	import type { ApiToken } from '#lib/api/types/ApiToken.js';
	import type { CreateTokenResponse } from '#lib/api/types/CreateTokenResponse.js';
	import type { TokenScope } from '#lib/api/types/TokenScope.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { getSession, tokensQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { ago, dateOnly, utcTitle } from '#lib/domain/format.js';
	import {
		DEFAULT_EXPIRES_DAYS,
		hasTokenDraftErrors,
		MAX_EXPIRES_DAYS,
		MAX_MACHINE_PREFIX_LEN,
		MAX_TOKEN_NAME_LEN,
		TOKEN_SCOPES,
		tokenStatus,
		validateTokenDraft,
		type TokenDraft
	} from '#lib/domain/tokens.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import ClientSetupTray from './ClientSetupTray.svelte';

	const session = getSession();
	const tokens = tokensQuery();

	const emptyDraft = (): TokenDraft => ({
		name: '',
		scopes: ['lab:read'],
		machinePrefix: '',
		expiresDays: DEFAULT_EXPIRES_DAYS
	});

	type ExpiryPreset = '7' | '30' | '90' | 'custom';
	const EXPIRY_PRESETS: { value: ExpiryPreset; label: string }[] = [
		{ value: '7', label: '7 days' },
		{ value: '30', label: '30 days' },
		{ value: '90', label: '90 days' },
		{ value: 'custom', label: 'Custom' }
	];

	let showForm = $state(false);
	let showSetup = $state(false);
	let mintedSetupOpen = $state(false);
	let draft = $state<TokenDraft>(emptyDraft());
	let expiryPreset = $state<ExpiryPreset>('90');
	let touched = $state(false);
	let creating = $state(false);
	let createError = $state<unknown>(null);
	let minted = $state<CreateTokenResponse | null>(null);
	let revoking = $state<ApiToken | null>(null);
	let revokeBusy = $state(false);
	let nameInput = $state<HTMLInputElement>();
	let expiresInput = $state<HTMLInputElement>();

	const baseUrl =
		typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com';

	const errors = $derived(validateTokenDraft(draft));
	const invalid = $derived(hasTokenDraftErrors(errors));

	// Active tokens first (newest first), followed by expired and revoked tokens.
	const sortedTokens = $derived.by(() => {
		const list = [...(tokens.data ?? [])];
		const rank = { active: 0, expired: 1, revoked: 2 } as const;
		return list.sort((a, b) => {
			const r = rank[tokenStatus(a)] - rank[tokenStatus(b)];
			if (r !== 0) return r;
			return Date.parse(b.created_at) - Date.parse(a.created_at);
		});
	});

	const activeCount = $derived(sortedTokens.filter((t) => tokenStatus(t) === 'active').length);

	function openForm() {
		draft = emptyDraft();
		expiryPreset = '90';
		touched = false;
		createError = null;
		showForm = true;
		queueMicrotask(() => nameInput?.focus());
	}

	function onExpiryPreset(next: ExpiryPreset) {
		if (next === 'custom') {
			queueMicrotask(() => {
				expiresInput?.focus();
				expiresInput?.select();
			});
			return;
		}
		draft.expiresDays = Number(next);
	}

	function onExpiryInput() {
		const days = draft.expiresDays;
		if (days === 7) expiryPreset = '7';
		else if (days === 30) expiryPreset = '30';
		else if (days === 90) expiryPreset = '90';
		else expiryPreset = 'custom';
	}

	function closeForm() {
		showForm = false;
		createError = null;
	}

	function toggleScope(scope: TokenScope) {
		if (draft.scopes.includes(scope)) {
			draft.scopes = draft.scopes.filter((s) => s !== scope);
		} else {
			draft.scopes = [...draft.scopes, scope];
		}
	}

	async function submit() {
		touched = true;
		if (invalid) return;
		creating = true;
		createError = null;
		const prefix = draft.machinePrefix.trim();
		try {
			const res = await api.createToken({
				name: draft.name.trim(),
				scopes: draft.scopes,
				...(prefix ? { machine_prefix: prefix } : {}),
				expires_in_days: draft.expiresDays
			});
			minted = res;
			mintedSetupOpen = false;
			showForm = false;
			draft = emptyDraft();
			expiryPreset = '90';
			touched = false;
			toasts.success(`API token “${res.token.name}” created`);
			void refresh(keys.tokens);
			void refresh(['audit']);
		} catch (e) {
			createError = e;
		} finally {
			creating = false;
		}
	}

	async function revokeToken(target: ApiToken) {
		revokeBusy = true;
		const ok = await attempt(
			async () => {
				await api.revokeToken(target.id);
				return true;
			},
			`Couldn’t revoke “${target.name}”`,
			() => void revokeToken(target)
		);
		revokeBusy = false;
		if (ok) {
			if (revoking?.id === target.id) revoking = null;
			if (minted?.token.id === target.id) minted = null;
			toasts.success(`API token “${target.name}” revoked`);
			void refresh(keys.tokens);
			void refresh(['audit']);
		}
	}

	function confirmRevoke() {
		if (revoking) void revokeToken(revoking);
	}

	// Column minimums + gaps (4 × 12) + horizontal padding (2 × 16) so Revoke never clips.
	const tableMinWidth = 220 + 240 + 110 + 120 + 96 + 4 * 12 + 2 * 16;
</script>

<svelte:head><title>API tokens · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>API tokens</h1>
			<p class="lead">
				Scoped Bearer tokens for <code class="mono">labctl</code> and MCP clients such as Claude Code.
				Tokens can never manage other tokens, reveal guest passwords, open consoles, or change admin settings.
			</p>
		</div>
		<div class="row g-8">
			<button
				type="button"
				class="btn btn-sec"
				aria-expanded={showSetup}
				aria-controls="client-setup-tray"
				onclick={() => (showSetup = !showSetup)}
			>
				<Icon name="terminal" />Client setup
			</button>
			{#if !showForm}
				<button type="button" class="btn btn-pri" onclick={openForm}>
					<Icon name="plus" />New token
				</button>
			{/if}
		</div>
	</div>

	{#if showSetup}
		<ClientSetupTray {baseUrl} onclose={() => (showSetup = false)} />
	{/if}

	{#if minted}
		<section class="card pad stack g-12 tray-in" aria-labelledby="minted-t">
			<div class="between">
				<h2 id="minted-t" class="sec-title">Copy this token now</h2>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (minted = null)}>
					Done
				</button>
			</div>
			<div class="note warn">
				<Icon name="warning" />
				<span>
					Shown once. Store it in a password manager, <code class="mono">labctl</code> config, or MCP
					client configuration before closing this banner.
				</span>
			</div>
			<div class="cmdbox">
				<div class="cmdbox-head">
					<span class="medium">{minted.token.name}</span>
					<CopyButton text={minted.secret} toastLabel="API token" class="btn btn-sm cmdbox-copy" />
				</div>
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<pre
					class="cmd secret-text"
					tabindex="0"
					role="region"
					aria-label="New API token">{minted.secret}</pre>
			</div>
			<div class="between g-10">
				<div class="row xs muted g-12">
					<span>Scopes: {minted.token.scopes.join(', ')}</span>
					{#if minted.token.machine_prefix}
						<span>Machine prefix: <code class="mono">{minted.token.machine_prefix}</code></span>
					{/if}
					{#if minted.token.expires_at}
						<span>Expires {dateOnly(minted.token.expires_at)}</span>
					{/if}
				</div>
				<button
					type="button"
					class="disclosure-btn"
					aria-expanded={mintedSetupOpen}
					aria-controls="minted-client-setup"
					onclick={() => (mintedSetupOpen = !mintedSetupOpen)}
				>
					<span>Client setup</span>
					<Icon name="chevronDown" size={14} />
				</button>
			</div>
			{#if mintedSetupOpen}
				<ClientSetupTray
					{baseUrl}
					embedded
					scopes={minted.token.scopes}
					machinePrefix={minted.token.machine_prefix}
					tokenName={minted.token.name}
				/>
			{/if}
		</section>
	{/if}

	{#if showForm}
		<section class="card pad stack g-16 tray-in" aria-labelledby="new-token-t">
			<div class="between">
				<h2 id="new-token-t" class="sec-title">New API token</h2>
				<button type="button" class="btn btn-gh btn-sm" onclick={closeForm}>Cancel</button>
			</div>
			<form
				class="stack g-16"
				novalidate
				onsubmit={(e) => {
					e.preventDefault();
					void submit();
				}}
			>
				<div class="field">
					<label class="label" for="token-name">Token name</label>
					<input
						bind:this={nameInput}
						id="token-name"
						class="input"
						type="text"
						maxlength={MAX_TOKEN_NAME_LEN}
						placeholder="work-laptop-claude-code"
						bind:value={draft.name}
						aria-invalid={touched && !!errors.name}
						aria-describedby="token-name-help"
					/>
					<span id="token-name-help" class="help {touched && errors.name ? 'err' : ''}">
						{(touched && errors.name) ||
							'A descriptive label so you know which device or client uses this token.'}
					</span>
				</div>

				<fieldset class="stack g-8 scope-group">
					<legend class="label">Scopes</legend>
					<div class="scope-grid">
						{#each TOKEN_SCOPES as s (s.scope)}
							{@const scopeBlocked = session.isViewer && s.scope !== 'lab:read'}
							<label class="check boxed">
								<input
									type="checkbox"
									disabled={scopeBlocked}
									checked={draft.scopes.includes(s.scope)}
									onchange={() => toggleScope(s.scope)}
								/>
								<span class="stack g-4 min-0">
									<span class="mono semi">{s.label}</span>
									<span class="xs muted">{s.description}</span>
								</span>
							</label>
						{/each}
					</div>
					{#if session.isViewer}
						<span class="help">Viewer accounts can only create read-only (`lab:read`) tokens.</span>
					{/if}
					{#if touched && errors.scopes}
						<span class="help err">{errors.scopes}</span>
					{/if}
				</fieldset>

				<div class="form-row">
					<div class="field grow-field">
						<label class="label" for="token-prefix">Machine name prefix (optional)</label>
						<input
							id="token-prefix"
							class="input mono"
							type="text"
							maxlength={MAX_MACHINE_PREFIX_LEN}
							placeholder="ai-"
							bind:value={draft.machinePrefix}
							aria-invalid={touched && !!errors.machinePrefix}
							aria-describedby="token-prefix-help"
						/>
						<span
							id="token-prefix-help"
							class="help {touched && errors.machinePrefix ? 'err' : ''}"
						>
							{(touched && errors.machinePrefix) ||
								'Restrict this token to machines whose names start with this prefix. Leave blank for all non-imported machines.'}
						</span>
					</div>

					<div class="field expires-field">
						<label class="label" for="token-expires">Expires in (days)</label>
						<div class="row g-8">
							<Segmented
								bind:value={expiryPreset}
								options={EXPIRY_PRESETS}
								label="Expiry preset"
								wrap
								onchange={onExpiryPreset}
							/>
							<input
								bind:this={expiresInput}
								id="token-expires"
								class="input num expiry-input"
								type="number"
								min="1"
								max={MAX_EXPIRES_DAYS}
								step="1"
								bind:value={draft.expiresDays}
								oninput={onExpiryInput}
								aria-invalid={touched && !!errors.expiresDays}
								aria-describedby="token-expires-help"
							/>
						</div>
						<span id="token-expires-help" class="help {touched && errors.expiresDays ? 'err' : ''}">
							{(touched && errors.expiresDays) || `1 to ${MAX_EXPIRES_DAYS} days (default 90).`}
						</span>
					</div>
				</div>

				{#if createError}
					<ErrorNote error={createError} context="Couldn’t create the API token" />
				{/if}

				<div class="row g-8">
					<button type="submit" class="btn btn-pri" disabled={creating}>
						{creating ? 'Creating…' : 'Create token'}
					</button>
					<button type="button" class="btn btn-gh" onclick={closeForm}>Cancel</button>
				</div>
			</form>
		</section>
	{/if}

	<section class="card clip-card reveal-rise" style="--i:0" aria-labelledby="tokens-list-t">
		<div class="pad between list-head">
			<div>
				<h2 id="tokens-list-t" class="sec-title">Your tokens</h2>
				<p class="sm muted sub-note">
					{#if tokens.data}
						{activeCount} active{#if sortedTokens.length > activeCount}, {sortedTokens.length -
								activeCount} inactive{/if}.
					{:else}
						Tokens you have created for CLI and MCP access.
					{/if}
				</p>
			</div>
		</div>

		{#if tokens.isPending}
			<div class="pad stack g-12 body-pad" aria-busy="true">
				{#each [1, 2] as i (i)}<Skeleton h="40px" />{/each}
			</div>
		{:else if tokens.isError}
			<div class="pad body-pad">
				<ErrorNote
					error={tokens.error}
					context="Couldn’t load your API tokens"
					onretry={() => tokens.refetch()}
				/>
			</div>
		{:else if sortedTokens.length === 0}
			<div class="pad stack g-12 body-pad">
				<p class="sm muted">
					No API tokens yet. Create one to connect <code class="mono">labctl</code> or an MCP client.
				</p>
				{#if !showForm}
					<div>
						<button type="button" class="btn btn-sec btn-sm" onclick={openForm}>
							<Icon name="plus" />New token
						</button>
					</div>
				{/if}
			</div>
		{:else}
			<!-- Focusable so keyboard users can scroll horizontally on narrow viewports. -->
			<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
			<div class="scroll" tabindex="0" role="region" aria-label="API tokens table">
				<div role="table" aria-label="API tokens" style:min-width="{tableMinWidth}px">
					<div role="row" class="trow head token-cols">
						<span role="columnheader">Token</span>
						<span role="columnheader">Scopes and prefix</span>
						<span role="columnheader">Last used</span>
						<span role="columnheader">Expires</span>
						<span role="columnheader"><span class="sr-only">Actions</span></span>
					</div>
					{#each sortedTokens as t (t.id)}
						{@const st = tokenStatus(t)}
						<div role="row" class="trow token-cols token-row" class:inactive={st !== 'active'}>
							<div role="cell" class="stack g-4 min-0">
								<div class="row g-6">
									<span class="semi wrap-any">{t.name}</span>
									{#if st === 'active'}
										<span class="chip ok"><StatusShape shape="circle" size={8} />Active</span>
									{:else if st === 'expired'}
										<span class="chip warn"><StatusShape shape="triangle" size={8} />Expired</span>
									{:else}
										<span class="chip"><StatusShape shape="square" size={8} />Revoked</span>
									{/if}
								</div>
								<span class="xs muted mono">{t.token_prefix}…</span>
							</div>
							<div role="cell" class="row g-6">
								{#each t.scopes as s (s)}
									<span class="chip mono">{s}</span>
								{/each}
								{#if t.machine_prefix}
									<span class="chip accent mono">prefix: {t.machine_prefix}</span>
								{:else}
									<span class="xs muted">All machines</span>
								{/if}
							</div>
							<div role="cell" class="sm muted num">
								{#if t.last_used_at}
									<span title={utcTitle(t.last_used_at)}>
										{ago(t.last_used_at, clock.now.getTime())}
									</span>
								{:else}
									Never
								{/if}
							</div>
							<div role="cell" class="sm muted num">
								{#if t.revoked_at}
									<span title={utcTitle(t.revoked_at)}>Revoked {dateOnly(t.revoked_at)}</span>
								{:else if t.expires_at}
									<span title={utcTitle(t.expires_at)}>{dateOnly(t.expires_at)}</span>
								{:else}
									Never
								{/if}
							</div>
							<div role="cell" class="ta-r">
								{#if !t.revoked_at}
									<button
										type="button"
										class="btn btn-red btn-sm"
										aria-label="Revoke {t.name}"
										onclick={() => (revoking = t)}
									>
										Revoke
									</button>
								{/if}
							</div>
						</div>
					{/each}
				</div>
			</div>
		{/if}
	</section>
</div>

<Dialog
	bind:open={
		() => !!revoking,
		(v) => {
			if (!v && !revokeBusy) revoking = null;
		}
	}
	alert
	title={revoking ? `Revoke “${revoking.name}”?` : 'Revoke token?'}
	description={revoking
		? `Any CLI or MCP client using ${revoking.token_prefix}… will immediately stop working. This cannot be undone.`
		: ''}
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={revokeBusy}
			onclick={() => (revoking = null)}
		>
			Cancel
		</button>
		<button type="button" class="btn btn-des" disabled={revokeBusy} onclick={confirmRevoke}>
			{revokeBusy ? 'Revoking…' : 'Revoke token'}
		</button>
	{/snippet}
</Dialog>

<style>
	.list-head {
		padding-bottom: 12px;
	}
	.sub-note {
		margin-top: 2px;
	}
	.body-pad {
		padding-top: 0;
	}
	.scope-group {
		border: 0;
		padding: 0;
		margin: 0;
	}
	.scope-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(230px, 1fr));
		gap: 10px;
	}
	.form-row {
		display: flex;
		flex-wrap: wrap;
		gap: 16px;
		align-items: flex-start;
	}
	.grow-field {
		flex: 1 1 280px;
		min-width: 0;
	}
	.expires-field {
		flex: 1 1 320px;
		min-width: 0;
	}
	.expiry-input {
		width: 92px;
		flex: 0 0 auto;
	}
	.secret-text {
		user-select: all;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.token-cols {
		grid-template-columns: minmax(220px, 1.5fr) minmax(240px, 2fr) 110px 120px 96px;
	}
	.token-row {
		min-height: 58px;
	}
	.token-row.inactive {
		opacity: 0.72;
	}
</style>
