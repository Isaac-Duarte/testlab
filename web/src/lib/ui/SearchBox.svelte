<script lang="ts">
	import Icon from './Icon.svelte';

	let {
		value = $bindable(''),
		label,
		placeholder,
		width = '260px'
	}: { value?: string; label: string; placeholder: string; width?: string } = $props();
	const id = $props.id();
</script>

<div class="search" style:width>
	<label for={id} class="sr-only">{label}</label>
	<Icon name="search" />
	<input {id} class="input" type="search" {placeholder} bind:value autocomplete="off" />
</div>
