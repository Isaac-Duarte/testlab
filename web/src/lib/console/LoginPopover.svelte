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
		ontype
	}: { machineId: string; live: boolean; ontype: (text: string) => void } = $props();

	let open = $state(false);
	let login = $state<MachineLogin | null>(null);
	let busy = $state(false);
	let problem = $state('');

	async function reveal() {
		busy = true;
		problem = '';
		try {
			login = await api.machineLogin(machineId);
		} catch (e) {
			problem =
				e instanceof LabApiError && e.status === 404
					? 'No Testlab-created account on this machine.'
					: (() => {
							const u = toUiError(e, 'Couldn’t show the sign-in details');
							return joinSentences(u.title, u.detail, u.hint);
						})();
		} finally {
			busy = false;
		}
	}

	function type(text: string) {
		ontype(text);
		open = false;
	}
</script>

<Popover.Root bind:open>
	<Popover.Trigger class="btn btn-gh btn-sm"><Icon name="lock" size={15} />Sign-in</Popover.Trigger>
	<Popover.Portal>
		<Popover.Content
			class="popover"
			sideOffset={8}
			align="end"
			style="width:340px;display:flex;flex-direction:column;gap:10px"
		>
			<span style="font-weight:600">Sign-in details</span>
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
			{#if problem}<span class="sm" role="alert">{problem}</span>{/if}
		</Popover.Content>
	</Popover.Portal>
</Popover.Root>
