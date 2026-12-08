<script lang="ts">
	import '@fontsource-variable/inter';
	import '@fontsource-variable/instrument-sans/wdth.css';
	import '@fontsource-variable/jetbrains-mono';
	import '../app.css';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
</script>

{@render children()}
