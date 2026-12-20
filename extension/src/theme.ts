export type ThemeSetting = 'dark' | 'light' | 'system';

export function isThemeSetting(value: unknown): value is ThemeSetting {
  return value === 'dark' || value === 'light' || value === 'system';
}

/**
 * Resolves an app/stored theme setting to the concrete document theme.
 * `defaultSetting` preserves each surface's fallback: popup defaults to dark,
 * options historically followed the OS preference.
 */
export function resolveTheme(
  setting: unknown,
  prefersLight: boolean,
  defaultSetting: ThemeSetting = 'dark',
): 'dark' | 'light' {
  const effective: ThemeSetting = isThemeSetting(setting) ? setting : defaultSetting;
  if (effective === 'light') return 'light';
  if (effective === 'system') return prefersLight ? 'light' : 'dark';
  return 'dark';
}
