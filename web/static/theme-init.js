// Apply the remembered theme before first paint (dark is the default).
try {
	if (localStorage.getItem('testlab-theme') === 'light') {
		document.documentElement.classList.remove('dark');
	}
} catch {
	// localStorage may be unavailable in restricted browsing contexts.
}
