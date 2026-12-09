<script lang="ts">
	let {
		w = '100%',
		h = '14px',
		r = 'var(--radius-sm)',
		class: cls = ''
	}: { w?: string; h?: string; r?: string; class?: string } = $props();
</script>

<span class="skel {cls}" style:width={w} style:height={h} style:border-radius={r} aria-hidden="true"
></span>
