<script lang="ts">
	// Registration code field in the agent profile editor: supports pasting a code when
	// creating or changing, or audited reveal and copy for an existing profile.
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import { revealAgentProfileCode } from '#lib/data/agent-actions.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { DEFAULT_CODE_HELP, MASKED_CODE } from '#lib/domain/agent.js';
	import Icon from '#lib/ui/Icon.svelte';
	import SettingText from '#lib/ui/SettingText.svelte';

	let {
		cur,
		isNew,
		code = $bindable(),
		codeEdit = $bindable(false),
		revealed = $bindable<string | null>(null),
		codeError
	}: {
		cur: AgentProfile | undefined;
		isNew: boolean;
		code: string;
		codeEdit: boolean;
		revealed: string | null;
		codeError: string;
	} = $props();

	let revealing = $state(false);

	async function toggleReveal() {
		if (revealed !== null) {
			revealed = null;
			return;
		}
		const p = cur;
		if (!p) return;
		revealing = true;
		const next = await revealAgentProfileCode(p.id);
		revealing = false;
		if (next !== undefined && cur?.id === p.id) revealed = next;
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
</script>

<div class="field">
	<label class="label" for="pcode">Registration code</label>
	{#if isNew || codeEdit}
		<div class="row">
			<input
				id="pcode"
				class="input mono code-input"
				type="text"
				bind:value={code}
				placeholder="Paste the registration code"
				spellcheck="false"
				autocomplete="off"
				aria-describedby="pcode-help"
				aria-invalid={!!codeError || undefined}
			/>
			{#if codeEdit}<button
					type="button"
					class="btn btn-gh"
					onclick={() => ((codeEdit = false), (code = ''))}
				>
					Keep the current code
				</button>{/if}
		</div>
		{#if codeError}
			<span id="pcode-help" class="help err" role="alert">{codeError}</span>
		{:else}
			<span id="pcode-help" class="help">
				{isNew ? 'From the ControlUp console.' : 'Replaces the stored code on save.'} Stored encrypted;
				only admins can show it.
			</span>
		{/if}
	{:else if cur}
		<div class="row">
			<!-- Never a password input: hidden is read-only masked text; Show swaps in the real value. -->
			<input
				id="pcode"
				class="input mono code-input code-readonly"
				class:code-masked={revealed === null}
				type="text"
				readonly
				value={revealed ?? (cur.code_set ? MASKED_CODE : 'No code stored')}
				aria-label={revealed !== null ? 'Registration code' : 'Registration code, hidden'}
				aria-describedby="pcode-help"
				spellcheck="false"
				autocomplete="off"
			/>
			{#if cur.code_set}
				<button
					type="button"
					class="btn btn-sec"
					aria-pressed={revealed !== null}
					disabled={revealing}
					onclick={toggleReveal}
				>
					<Icon name="eye" />{revealed !== null ? 'Hide' : revealing ? 'Showing…' : 'Show'}
				</button>
				{#if revealed !== null}<button type="button" class="btn btn-gh" onclick={copyCode}>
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
	<div class="codehelp-body">
		<SettingText key="agent_code_help" fallback={DEFAULT_CODE_HELP} canEdit label="Help text" />
	</div>
</details>

<style>
	.code-input {
		flex: 1 1 260px;
	}
	.code-readonly {
		letter-spacing: 0.04em;
	}
	.code-masked {
		color: var(--muted-foreground);
	}
	.codehelp {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
	}
	.codehelp summary {
		cursor: pointer;
		font-weight: 600;
		font-size: 13px;
	}
	.codehelp-body {
		margin-top: 8px;
	}
</style>
