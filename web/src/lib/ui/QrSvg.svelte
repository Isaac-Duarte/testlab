<script lang="ts">
	// Pure client-side SVG QR code rendered directly from a UTF-8 string (e.g. `otpauth://`).
	// Zero external server requests and pure SVG path rendering.
	import { encodeQrCode } from '#lib/domain/qr.js';

	let {
		value,
		size = 200,
		label = 'Authenticator QR code'
	}: {
		value: string;
		size?: number;
		label?: string;
	} = $props();

	const qr = $derived.by(() => {
		try {
			return encodeQrCode(value);
		} catch {
			return null;
		}
	});
</script>

{#if qr}
	<div class="qr-frame" style:width="{size}px" style:height="{size}px">
		<svg
			viewBox={qr.viewBox}
			width={size}
			height={size}
			role="img"
			aria-label={label}
			shape-rendering="crispEdges"
		>
			<rect width="100%" height="100%" fill="#ffffff" />
			<path d={qr.path} fill="#111111" />
		</svg>
	</div>
{/if}

<style>
	.qr-frame {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		padding: 8px;
		border-radius: var(--radius-md);
		border: 1px solid var(--border);
		background: #ffffff;
	}
	.qr-frame svg {
		display: block;
		width: 100%;
		height: 100%;
	}
</style>
