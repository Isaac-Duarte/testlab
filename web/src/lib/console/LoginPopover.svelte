<script lang="ts">
	// Console toolbar: the machine's sign-in details, behind an explicit click (audited), with
	// "Type it" so nobody has to retype a random password into a login prompt.
	import { Popover } from 'bits-ui';
	import { api, LabApiError } from '#lib/api/client.js';
	import type { MachineLogin } from '#lib/api/types/MachineLogin.js';
	import { joinSentences, toUiError } from '#lib/api/errors.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		machineId,
		live,
		ontype,
		inline = false,
		onclose
	}: {
		machineId: string;
		live: boolean;
		ontype: (text: string) => void;
		inline?: boolean;
		onclose?: () => void;
	} = $props();

	let open = $state(false);
	let login = $state<MachineLogin | null>(null);
	let busy = $state(false);
	let problem = $state('');
	let lastMachineId = $state('');

	$effect(() => {
		if (machineId !== lastMachineId) {
			lastMachineId = machineId;
			login = null;
			problem = '';
			busy = false;
			open = false;
		}
	});

	async function reveal() {
		const reqId = machineId;
		busy = true;
		problem = '';
		try {
			const res = await api.machineLogin(reqId);
			if (reqId !== machineId) return;
			login = res;
		} catch (e) {
			if (reqId !== machineId) return;
			problem =
				e instanceof LabApiError && e.status === 404
					? 'No Testlab-created account on this machine.'
					: (() => {
							const u = toUiError(e, 'Couldn’t show the sign-in details');
							return joinSentences(u.title, u.detail, u.hint);
						})();
		} finally {
			if (reqId === machineId) busy = false;
		}
	}

	function type(text: string) {
		ontype(text);
		open = false;
		onclose?.();
	}
</script>

{#snippet details()}
	<div class="login-head">
		<span style="font-weight:600">Sign-in details</span>
		{#if inline && onclose}
			<button type="button" class="btn btn-gh btn-sm" onclick={onclose}>Close</button>
		{/if}
	</div>
	{#if login}
		{#each [{ k: 'User name', v: login.username }, { k: 'Password', v: login.password }] as { k, v } (k)}
			<div style="display:flex;flex-direction:column;gap:4px">
				<span class="xs muted">{k}</span>
				<div style="display:flex;gap:6px;align-items:center">
					<span class="mono" style="flex:1;overflow-wrap:anywhere;user-select:all">{v}</span>
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={!live}
						onclick={() => type(v)}
						aria-label="Type the {k.toLowerCase()} into the machine"
					>
						Type it
					</button>
				</div>
			</div>
		{/each}
		<span class="xs muted">
			“Type it” types at the machine’s cursor. Recorded in the audit log.
		</span>
	{:else}
		<span class="sm muted">
			The account Testlab created on this machine. Showing it is recorded in the audit log.
		</span>
		<button
			type="button"
			class="btn btn-pri btn-sm"
			style="align-self:flex-start"
			disabled={busy}
			onclick={reveal}
		>
			{busy ? 'Getting it…' : 'Show sign-in details'}
		</button>
	{/if}
	{#if problem}<span class="sm err-text" role="alert">{problem}</span>{/if}
{/snippet}

{#if inline}
	<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
	<div
		class="login-inline"
		role="region"
		aria-label="Sign-in details"
		onkeydown={(e) => {
			if (e.key === 'Escape') onclose?.();
		}}
	>
		{@render details()}
	</div>
{:else}
	<Popover.Root bind:open>
		<Popover.Trigger class="btn btn-gh btn-sm">
			<Icon name="lock" size={15} />Sign-in
		</Popover.Trigger>
		<Popover.Portal>
			<Popover.Content
				class="dark popover login-pop"
				sideOffset={8}
				align="end"
				style="width:340px;display:flex;flex-direction:column;gap:10px"
			>
				{@render details()}
			</Popover.Content>
		</Popover.Portal>
	</Popover.Root>
{/if}

<style>
	.login-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
	}
	.login-inline {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	:global(.popover.login-pop) {
		background: var(--console-surface);
		border-color: var(--console-border);
	}
</style>
