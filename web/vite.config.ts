import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

// SPA: labd embeds `build/` and serves index.html for unknown routes.
export default defineConfig({
	plugins: [
		sveltekit({
			compilerOptions: {
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},
			adapter: adapter({ fallback: 'index.html', strict: false })
		})
	],
	server: {
		// `npm run dev` talks to a local labd (dev_user mode)
		proxy: { '/api': { target: 'http://127.0.0.1:7600', changeOrigin: false } }
	}
});
