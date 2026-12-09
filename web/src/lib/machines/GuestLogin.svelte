<script lang="ts">
	// "Show login": the guest's local account (user name + password), behind an explicit click.
	// Every reveal is written to the audit log (labd does it); we say so before and after.
	import { api, LabApiError } from '#lib/api/client.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineLogin } from '#lib/api/types/MachineLogin.js';
	import { refresh } from '#lib/data/actions.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { m }: { m: Machine } = $props();

	let login = $state<MachineLogin | null>(null);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let none = $state(false);
	let said = $state('');
	let hideBtn = $state<HTMLButtonElement>();

	async function reveal() {
		busy = true;
		error = null;
		try {
			login = await api.machineLogin(m.id);
			said = `Login shown: user name ${login.username}. The password is next to it.`;
			void refresh(['audit']);
			queueMicrotask(() => hideBtn?.focus());
		} catch (e) {
			if (e instanceof LabApiError && e.status === 404) none = true;
			else error = e;
		} finally {
			busy = false;
		}
	}

	function hide() {
		login = null;
		said = 'Login hidden.';
	}

	async function copy(text: string, what: string) {
		try {
			await navigator.clipboard.writeText(text);
			toasts.success(`${what} copied`);
		} catch {
			toasts.error(
				`Couldn’t copy the ${what.toLowerCase()}`,
				'The browser didn’t allow it.',
				'Select the text and copy it manually.'
			);
		}
	}
</script>

<section class="card pad stack" style="gap:12px" aria-labelledby="login-t">
	<div
		style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
	>
		<h2 id="login-t" class="sec-title">Sign-in inside the machine</h2>
		{#if login}<button bind:this={hideBtn} type="button" class="btn btn-gh btn-sm" onclick={hide}>
				<Icon name="eye" />Hide
			</button>{/if}
	</div>
	{#if none}
		<p class="sm muted">
			No Testlab-created account on this machine. Use the account set up during install.
		</p>
	{:else if login}
		<dl class="stack" style="gap:8px;margin:0">
			{#each [{ k: 'User name', v: login.username }, { k: 'Password', v: login.password }, { k: m.os === 'windows' ? 'Computer name' : 'Host name', v: login.hostname }] as { k, v } (k)}
				<div
					style="display:grid;grid-template-columns:120px minmax(0,1fr) auto;gap:10px;align-items:center"
				>
					<dt class="sm muted">{k}</dt>
					<dd class="mono" style="margin:0;overflow-wrap:anywhere;user-select:all">{v}</dd>
					{#if k !== 'Computer name' && k !== 'Host name'}
						<button
							type="button"
							class="btn btn-gh btn-sm"
							onclick={() => copy(v, k)}
							aria-label="Copy the {k.toLowerCase()}"
						>
							<Icon name="clipboard" />Copy
						</button>
					{:else}<span></span>{/if}
				</div>
			{/each}
		</dl>
		<p class="xs muted">
			Recorded in the audit log.
			{m.os === 'windows'
				? 'Remote Desktop signs in automatically. Use these for “Run as administrator” or a locked screen.'
				: 'For the terminal login prompt. The password also works for sudo and SSH.'}
		</p>
	{:else}
		<p class="sm muted">
			The account Testlab created on this machine. Showing it is recorded in the audit log.
		</p>
		<button
			type="button"
			class="btn btn-sec btn-sm"
			style="align-self:flex-start"
			disabled={busy}
			onclick={reveal}
		>
			<Icon name="lock" />{busy ? 'Getting it…' : 'Show login'}
		</button>
	{/if}
	{#if error}<ErrorNote {error} context="Couldn’t show the login" onretry={reveal} />{/if}
	<span class="sr-only" role="status">{said}</span>
</section>
