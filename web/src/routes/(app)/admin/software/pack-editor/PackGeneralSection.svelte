<script lang="ts">
	// General metadata and health-recheck settings for a Software Pack manifest.
	import type { PackManifest } from '#lib/api/types/PackManifest.js';

	let {
		manifest = $bindable(),
		readOnly,
		isNew
	}: {
		manifest: PackManifest;
		readOnly: boolean;
		isNew: boolean;
	} = $props();
</script>

<div class="two-col">
	<div class="field">
		<label class="label" for="pk-name">Name</label>
		<input
			id="pk-name"
			class="input"
			required
			disabled={readOnly}
			bind:value={manifest.name}
			placeholder="Sysmon"
		/>
	</div>
	<div class="field">
		<label class="label" for="pk-slug">Slug</label>
		<input
			id="pk-slug"
			class="input mono"
			required
			disabled={readOnly || !isNew}
			bind:value={manifest.slug}
			placeholder="sysmon"
		/>
		<span class="help">Lowercase letters, digits, hyphens.</span>
	</div>
</div>
<div class="two-col">
	<div class="field">
		<label class="label" for="pk-ver">Version</label>
		<input
			id="pk-ver"
			class="input mono"
			required
			disabled={readOnly}
			bind:value={manifest.version}
		/>
	</div>
	<div class="field">
		<label class="label" for="pk-cat">Category</label>
		<input
			id="pk-cat"
			class="input"
			required
			disabled={readOnly}
			bind:value={manifest.category}
			placeholder="endpoint-agent, diagnostics, general"
		/>
	</div>
</div>
<div class="field">
	<label class="label" for="pk-desc">Description</label>
	<textarea
		id="pk-desc"
		class="input"
		rows="2"
		disabled={readOnly}
		bind:value={manifest.description}></textarea>
</div>
<div class="row g-16">
	<label class="check">
		<input type="checkbox" disabled={readOnly} bind:checked={manifest.health.on_revert} />
		<span class="sm">Recheck health after snapshot revert</span>
	</label>
	<label class="check">
		<input type="checkbox" disabled={readOnly} bind:checked={manifest.health.on_boot} />
		<span class="sm">Recheck health after boot</span>
	</label>
</div>

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
</style>
