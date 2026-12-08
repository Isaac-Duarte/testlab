<script lang="ts" module>
	import type { OsKind } from '#lib/domain/catalog.js';
	export const OS_PATHS: Record<OsKind, string> = {
		win: 'M5.5 4.5h13a2.5 2.5 0 0 1 2.5 2.5v10a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 17V7a2.5 2.5 0 0 1 2.5-2.5ZM3 9h18M6 6.75h.01M8.5 6.75h.01',
		linux: 'M5 7l5 5-5 5M12.5 17.5H19',
		cros: 'M6.5 5h11A1.5 1.5 0 0 1 19 6.5v7a1.5 1.5 0 0 1-1.5 1.5h-11A1.5 1.5 0 0 1 5 13.5v-7A1.5 1.5 0 0 1 6.5 5ZM2.5 19h19',
		mac: 'M9 9V6.5A2.5 2.5 0 1 0 6.5 9H17.5A2.5 2.5 0 1 0 15 6.5V17.5A2.5 2.5 0 1 0 17.5 15H6.5A2.5 2.5 0 1 0 9 17.5Z',
		gpu: 'M8 6h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2ZM10 9.5h4a.5.5 0 0 1 .5.5v4a.5.5 0 0 1-.5.5h-4a.5.5 0 0 1-.5-.5v-4a.5.5 0 0 1 .5-.5ZM9 2.5v3M15 2.5v3M9 18.5v3M15 18.5v3M2.5 9h3M2.5 15h3M18.5 9h3M18.5 15h3'
	};
	const CLS: Record<OsKind, string> = { win: 'k-win', linux: 'k-linux', cros: 'k-cros', mac: 'k-mac', gpu: 'k-gpu' };
</script>

<script lang="ts">
	let { kind, size = 'md' }: { kind: OsKind; size?: 'sm' | 'md' | 'lg' } = $props();
	const px = $derived(size === 'sm' ? 18 : size === 'lg' ? 28 : 22);
</script>

<span class="os {size === 'md' ? '' : size} {CLS[kind]}"
	><svg width={px} height={px} viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"
		><path d={OS_PATHS[kind]}></path></svg
	></span
>
