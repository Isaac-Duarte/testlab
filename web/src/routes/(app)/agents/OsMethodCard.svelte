<script lang="ts">
	// One OS block inside the agent profile editor: switches between Automatic (installer +
	// silent command), Guided (Markdown checklist with preview), and Off.
	import type { AgentMethod } from '#lib/api/types/AgentMethod.js';
	import type { InstallerFile } from '#lib/api/types/InstallerFile.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import {
		COMMAND_PLACEHOLDERS,
		DEFAULT_COMMANDS,
		moveItem,
		noStepsText,
		type MethodDraft
	} from '#lib/domain/agent.js';
	import type { OsKind } from '#lib/domain/catalog.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import InstallerUpload from './InstallerUpload.svelte';

	let {
		profileId,
		osKey,
		osName,
		osKind,
		osFormat,
		methodDraft = $bindable(),
		preview = $bindable(false),
		installer,
		isNew,
		dirty,
		fieldError,
		nameOf
	}: {
		profileId: string | undefined;
		osKey: OsFamily;
		osName: string;
		osKind: OsKind;
		osFormat: string;
		methodDraft: MethodDraft;
		preview: boolean;
		installer: InstallerFile | null;
		isNew: boolean;
		dirty: boolean;
		fieldError: (field: string) => string;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
	} = $props();

	function setMethod(method: AgentMethod) {
		methodDraft.method = method;
		if (method === 'automatic' && !methodDraft.command.trim()) {
			methodDraft.command = DEFAULT_COMMANDS[osKey];
		}
	}

	const cmdErr = $derived(fieldError(`${osKey}.command`));
	const stepsErr = $derived(fieldError(`${osKey}.steps`));
</script>

<div class="method">
	<div class="row head-row">
		<span class="row g-10">
			<OsIcon kind={osKind} size="sm" /><span class="semi">{osName}</span>
		</span>
		<div class="seg" role="group" aria-label="Install method for {osName}">
			<button
				type="button"
				aria-pressed={methodDraft.method === 'automatic'}
				onclick={() => setMethod('automatic')}
			>
				Automatic
			</button>
			<button
				type="button"
				aria-pressed={methodDraft.method === 'guided'}
				onclick={() => setMethod('guided')}
			>
				Guided
			</button>
			<button
				type="button"
				aria-pressed={methodDraft.method === 'off'}
				onclick={() => setMethod('off')}
			>
				Off
			</button>
		</div>
	</div>

	{#if methodDraft.method === 'automatic'}
		<InstallerUpload
			{profileId}
			{osKey}
			{osName}
			{osFormat}
			bind:methodDraft
			{installer}
			{isNew}
			{dirty}
			downloadUrlError={fieldError(`${osKey}.download_url`)}
			{nameOf}
		/>
		<div class="field">
			<label class="label" for="cmd-{osKey}">Silent-install command</label>
			<textarea
				id="cmd-{osKey}"
				class="input mono"
				rows="3"
				spellcheck="false"
				bind:value={methodDraft.command}
				aria-describedby="{cmdErr ? `cmd-${osKey}-err ` : ''}cmd-{osKey}-help"
				aria-invalid={!!cmdErr || undefined}></textarea>
			{#if cmdErr}<span id="cmd-{osKey}-err" class="help err" role="alert">{cmdErr}</span>{/if}
			<span id="cmd-{osKey}-help" class="help">
				Runs inside the machine after the installer is copied in. Placeholders:
				{#each COMMAND_PLACEHOLDERS as [ph, what], i (ph)}<code class="mono">{ph}</code>
					{what}{i < COMMAND_PLACEHOLDERS.length - 1 ? '; ' : '.'}{/each}
			</span>
		</div>
	{:else if methodDraft.method === 'guided'}
		<div class="row guided-head">
			<span class="xs muted guided-note">
				Shown as a checklist on the machine’s Agent tab. The agent is marked installed when every
				step is ticked.
			</span>
			<div class="seg" role="group" aria-label="Edit or preview the {osName} steps">
				<button type="button" aria-pressed={!preview} onclick={() => (preview = false)}>
					Write
				</button>
				<button type="button" aria-pressed={preview} onclick={() => (preview = true)}>
					Preview
				</button>
			</div>
		</div>
		{#if preview}
			{#if methodDraft.steps.filter((s) => s.trim()).length === 0}
				<p class="sm warn-text">{noStepsText('editor')}</p>
			{:else}
				<ol class="steps">
					{#each methodDraft.steps.filter((s) => s.trim()) as s, i (i)}<li>
							<Markdown text={s} />
						</li>{/each}
				</ol>
			{/if}
		{:else}
			<ol class="stack g-8 step-list">
				{#each methodDraft.steps as _, i (i)}
					<li class="step-row">
						<label class="xs muted step-num" for="step-{osKey}-{i}">Step {i + 1}</label>
						<textarea
							id="step-{osKey}-{i}"
							class="input"
							rows="2"
							bind:value={methodDraft.steps[i]}
							placeholder="What to do, in Markdown"
							aria-invalid={(i === 0 && !!stepsErr) || undefined}
							aria-describedby={i === 0 && stepsErr ? `steps-${osKey}-err` : undefined}></textarea>
						<span class="stack move-btns">
							<button
								type="button"
								class="btn btn-gh btn-sm btn-icon"
								aria-label="Move step {i + 1} up"
								disabled={i === 0}
								onclick={() => (methodDraft.steps = moveItem(methodDraft.steps, i, -1))}
							>
								↑
							</button>
							<button
								type="button"
								class="btn btn-gh btn-sm btn-icon"
								aria-label="Move step {i + 1} down"
								disabled={i === methodDraft.steps.length - 1}
								onclick={() => (methodDraft.steps = moveItem(methodDraft.steps, i, 1))}
							>
								↓
							</button>
						</span>
						<button
							type="button"
							class="btn btn-gh btn-sm btn-icon"
							aria-label="Remove step {i + 1}"
							onclick={() => (methodDraft.steps = methodDraft.steps.filter((_, j) => j !== i))}
						>
							<Icon name="x" size={15} />
						</button>
					</li>
				{/each}
			</ol>
			{#if stepsErr}<span id="steps-{osKey}-err" class="help err" role="alert">
					{stepsErr}
				</span>{/if}
			{#if methodDraft.steps.length === 0}<p class="sm warn-text">{noStepsText('editor')}</p>{/if}
			<div>
				<button
					type="button"
					class="btn btn-sec btn-sm"
					onclick={() => (methodDraft.steps = [...methodDraft.steps, ''])}
				>
					<Icon name="plus" size={15} />Add step
				</button>
			</div>
			<span class="help">
				Markdown: **bold**, *italic*, `code`, [links](https://…), and lists starting with “- ”.
			</span>
		{/if}
	{:else}
		<p class="xs muted">
			Off: the wizard says this profile doesn’t install the agent on {osName}.
		</p>
	{/if}
</div>

<style>
	.method {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px;
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.head-row {
		gap: 10px;
		justify-content: space-between;
	}
	.guided-head {
		justify-content: space-between;
	}
	.guided-note {
		flex: 1 1 260px;
	}
	.warn-text {
		color: var(--status-busy-text);
	}
	.steps {
		list-style: decimal;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 6px;
		margin: 0;
	}
	.step-list {
		list-style: none;
		padding: 0;
		margin: 0;
	}
	.step-row {
		display: flex;
		gap: 8px;
		align-items: flex-start;
	}
	.step-num {
		padding-top: 8px;
		min-width: 48px;
	}
	.step-row textarea {
		flex: 1 1 auto;
		min-width: 0;
	}
	.move-btns {
		gap: 2px;
	}
</style>
