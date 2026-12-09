<script lang="ts">
	// Banner for screens whose backend isn't built yet. Says plainly that the data is a sample.
	import Icon from './Icon.svelte';

	let { what, when = 'a later release' }: { what: string; when?: string } = $props();
</script>

<div class="note info" role="note" style="align-items:center">
	<Icon name="info" size={18} />
	<span style="flex:1">
		<b style="font-weight:600">Coming soon.</b>
		{what} arrives in {when}. Everything below is
		<b style="font-weight:600">sample data</b> so you can see how it will work; nothing here changes the
		host.
	</span>
	<span class="chip accent">Sample data</span>
</div>
