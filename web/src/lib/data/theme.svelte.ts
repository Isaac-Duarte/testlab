// Dark by default, light on request; the choice is remembered in localStorage.
// app.html applies the stored theme before first paint, so there is no flash.
export type Theme = 'dark' | 'light';
export const THEME_KEY = 'testlab-theme';

function stored(): Theme {
	try {
		return localStorage.getItem(THEME_KEY) === 'light' ? 'light' : 'dark';
	} catch {
		return 'dark';
	}
}

class ThemeStore {
	current = $state<Theme>(typeof localStorage === 'undefined' ? 'dark' : stored());

	set(t: Theme) {
		this.current = t;
		document.documentElement.classList.toggle('dark', t === 'dark');
		try {
			localStorage.setItem(THEME_KEY, t);
		} catch {
			// private mode: the toggle still works for this visit
		}
	}

	toggle() {
		this.set(this.current === 'dark' ? 'light' : 'dark');
	}
}

export const theme = new ThemeStore();
