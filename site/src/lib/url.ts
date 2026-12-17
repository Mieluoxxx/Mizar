export type Locale = 'zh' | 'en';



export function getNormalizedBase(): string {
  const raw = import.meta.env.BASE_URL || '/';
  const withLead = raw.startsWith('/') ? raw : `/${raw}`;
  return withLead.length > 1 && withLead.endsWith('/')
    ? withLead.slice(0, -1)
    : withLead;
}

function stripBase(pathname: string): string {
  const base = getNormalizedBase();
  if (base === '/') return pathname || '/';
  if (pathname === base) return '/';
  if (pathname.startsWith(`${base}/`)) {
    return pathname.slice(base.length) || '/';
  }
  return pathname || '/';
}

export function getLocaleFromUrl(url: URL): Locale {
  const path = stripBase(url.pathname);
  return path === '/en' || path.startsWith('/en/') ? 'en' : 'zh';
}

export function normalizeContentSlug(entryId: string): string {
  const withoutExt = entryId.replace(/\.mdx?$/, '').replace(/^\/+|\/+$/g, '');
  if (withoutExt === '' || withoutExt === 'index' || withoutExt === 'intro') {
    return 'intro';
  }
  return withoutExt.replace(/\/index$/, '');
}

export function splitLocaleContentId(entryId: string): {
  locale: Locale;
  slug: string;
} {
  const withoutExt = entryId.replace(/\.mdx?$/, '').replace(/^\/+|\/+$/g, '');
  if (withoutExt === 'en' || withoutExt.startsWith('en/')) {
    const rest = withoutExt === 'en' ? '' : withoutExt.slice(3);
    return {
      locale: 'en',
      slug: normalizeContentSlug(rest),
    };
  }
  return {
    locale: 'zh',
    slug: normalizeContentSlug(withoutExt),
  };
}

export function docHref(slug: string, locale: Locale = 'zh'): string {
  const base = getNormalizedBase();
  const [rawPath, hash] = slug.split('#');
  const clean =
    locale === 'en'
      ? splitLocaleContentId(rawPath).slug
      : normalizeContentSlug(rawPath);
  const path =
    locale === 'en'
      ? clean === 'intro'
        ? '/en/'
        : `/en/${clean}/`
      : clean === 'intro'
        ? '/'
        : `/${clean}/`;
  const joined = base === '/' ? path : `${base}${path}`;
  return hash ? `${joined}#${hash}` : joined;
}

export function assetHref(path: string): string {
  const base = getNormalizedBase();
  const clean = path.replace(/^\/+/, '');
  return base === '/' ? `/${clean}` : `${base}/${clean}`;
}

export function normalizeRouteSlug(pathname: string): string {
  return splitLocaleContentId(stripBase(pathname)).slug;
}

export function getGithubRepoUrl(): string {
  const proc = (
    globalThis as { process?: { env?: Record<string, string | undefined> } }
  ).process;
  const envRepo = proc?.env?.GITHUB_REPOSITORY?.trim() || '';
  if (envRepo && envRepo.includes('/')) {
    return `https://github.com/${envRepo}`;
  }
  return 'https://github.com/Mieluoxxx/Mizar';
}

export function getEditPageUrl(
  slug: string,
  filePath?: string,
  locale?: Locale,
): string {
  const repo = getGithubRepoUrl();
  if (filePath) {
    const normalized = filePath.replace(/\\/g, '/').replace(/^\/+/, '');
    const docsMarker = 'src/content/docs/';
    const markerIdx = normalized.indexOf(docsMarker);
    const repoRelative =
      markerIdx !== -1
        ? `site/${normalized.slice(markerIdx)}`
        : normalized.startsWith('site/')
          ? normalized
          : `site/${normalized}`;
    return `${repo}/blob/main/${repoRelative}`;
  }
  const split = splitLocaleContentId(slug);
  const activeLocale = locale ?? split.locale;
  const rel = split.slug;
  const localePrefix = activeLocale === 'en' ? 'en/' : '';
  return `${repo}/blob/main/site/src/content/docs/${localePrefix}${rel}.mdx`;
}
