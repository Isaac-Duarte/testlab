<script lang="ts">
	// An org setting shown as Markdown, with Edit / Preview / Save for admins
	// (GET/PUT /api/settings/{key}). Shows `fallback` until an admin saves something.
	import { createQuery, useQueryClient } from '@tanstack/svelte-query';
	import { toUiError } from '#lib/api/errors.js';
	import { getSetting, putSetting, type SettingKey } from '#lib/api/settings.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import Icon from './Icon.svelte';
	import Markdown from './Markdown.svelte';
	import Skeleton from './Skeleton.svelte';

	let {
		key,
		fallback,
		canEdit,
		label,
		placeholder = ''
	}: {
		key: SettingKey;
		fallback: string;
		canEdit: boolean;
		label: string;
		placeholder?: string;
	} = $props();

	const qc = useQueryClient();
	const setting = createQuery(() => ({
		queryKey: ['settings', key],
		queryFn: () => getSetting(key, fallback)
	}));
	let draft = $state<string | null>(null);
	let tab = $state<'write' | 'preview'>('write');
	let saving = $state(false);
	const text = $derived(setting.data?.value ?? fallback);

	async function save() {
		if (draft === null) return;
		saving = true;
		try {
			await putSetting(key, draft);
			toasts.success(`${label} saved`, 'Visible to everyone now.');
			draft = null;
			await qc.invalidateQueries({ queryKey: ['settings', key] });
		} catch (e) {
			const u = toUiError(e, `Couldn’t save the ${label.toLowerCase()}`);
			toasts.error(u.title, u.detail, u.hint);
		}
		saving = false;
	}
</script>

{#if setting.isPending}
	<Skeleton h="40px" />
{:else if draft !== null}
	<div class="stack" style="gap:8px">
		<div class="seg" role="group" aria-label="Edit or preview">
			<button type="button" aria-pressed={tab === 'write'} onclick={() => (tab = 'write')}>
				Write
			</button>
			<button type="button" aria-pressed={tab === 'preview'} onclick={() => (tab = 'preview')}>
				Preview
			</button>
		</div>
		{#if tab === 'write'}
			<label class="sr-only" for="setting-{key}">{label} (Markdown)</label>
			<textarea id="setting-{key}" class="input mono" rows="5" bind:value={draft} {placeholder}
			></textarea>
			<span class="help">
				Markdown: **bold**, *italic*, `code`, [links](https://…), and lists starting with “- ”.
			</span>
		{:else}
			<Markdown text={draft} />
		{/if}
		<div class="row">
			<button type="button" class="btn btn-pri btn-sm" disabled={saving} onclick={save}>
				{saving ? 'Saving…' : 'Save'}
			</button>
			<button type="button" class="btn btn-gh btn-sm" onclick={() => (draft = null)}>Cancel</button>
		</div>
	</div>
{:else}
	{#if text.trim()}
		<Markdown {text} />
	{/if}
	{#if canEdit}
		<div class="row" style="gap:10px">
			<button
				type="button"
				class="link-btn sm"
				onclick={() => ((draft = setting.data?.isDefault ? '' : text), (tab = 'write'))}
			>
				<Icon name="edit" size={14} />{setting.data?.isDefault
					? `Add ${label.toLowerCase()}`
					: 'Edit'}
			</button>
			{#if setting.data && !setting.data.isDefault && setting.data.updated_at}<span
					class="xs muted"
				>
					Changed by {setting.data.updated_by ?? 'an admin'}, {new Date(
						setting.data.updated_at
					).toLocaleDateString(undefined, { dateStyle: 'medium' })}
				</span>{/if}
		</div>
	{/if}
{/if}
