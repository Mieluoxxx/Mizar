import { getCalloutDefaultTitle, getUiStrings } from '../data/i18n';
import type { Locale } from './url';


export function cleanMdxToMarkdown(
  title: string,
  rawBody: string,
  locale: Locale = 'zh',
): string {
  const ui = getUiStrings(locale);
  let body = rawBody.replace(/^import\s+[\s\S]*?;\s*\n?/gm, '');
  const exportedTabs = new Map<string, string>();
  body = body.replace(
    /^export\s+const\s+(\w+)\s*=\s*(\[[\s\S]*?\]);\s*\n?/gm,
    (_m, name: string, arrSrc: string) => {
      exportedTabs.set(name, arrSrc);
      return '';
    },
  );

  body = body.replace(
    /^(`{3,4})([^\s`]+)[ \t]+(?=[^\n]*(?:\btitle=|\bkind=))([^\n]+)$/gm,
    (_m, fence: string, lang: string, meta: string) => {
      const titleMatch = meta.match(/\btitle="([^"]*)"|\btitle='([^']*)'/);
      const blockTitle = titleMatch?.[1] ?? titleMatch?.[2];
      const prefix = blockTitle ? `**${blockTitle}**\n\n` : '';
      return `${prefix}${fence}${lang}`;
    },
  );

  body = body.replace(/<DiagramEmbed\b([\s\S]*?)\/>/g, (_m, attrs: string) => {
    const idMatch = attrs.match(/\bid="([^"]+)"/);
    const titleMatch = attrs.match(/\btitle="([^"]+)"/);
    const captionMatch = attrs.match(/\bcaption="([^"]+)"/);
    const diagramTitle = titleMatch
      ? titleMatch[1]
      : idMatch?.[1] || ui.diagramDefaultTitle;
    const captionLine = captionMatch ? `\n> ${captionMatch[1]}` : '';
    const prefix = locale === 'en' ? 'Diagram:' : '图解：';
    return `> **${prefix}${locale === 'en' ? ' ' : ''}${diagramTitle}**${captionLine}`;
  });

  body = body.replace(/^[ \t]*<DocCard\b([\s\S]*?)\/?>/gm, (_m, attrs: string) => {
    const titleMatch = attrs.match(/\btitle="([^"]+)"/);
    const descMatch = attrs.match(/\bdescription="([^"]+)"/);
    if (!titleMatch && !descMatch) return '';
    const sep = locale === 'en' ? ': ' : '：';
    return `- **${titleMatch?.[1] || ''}**${sep}${descMatch?.[1] || ''}`;
  });

  const formatTabArray = (arrSrc: string): string => {
    const blocks: string[] = [];
    const tabRegex = /\{\s*label:\s*'([^']+)',\s*lang:\s*'([^']+)',\s*code:\s*`([\s\S]*?)`,?\s*\}/g;
    let match: RegExpExecArray | null;
    while ((match = tabRegex.exec(arrSrc)) !== null) {
      const [, label, lang, code] = match;
      const normalizedCode = code.replace(/\\\$\{/g, '${').replace(/\\`/g, '`').trim();
      const fence = normalizedCode.includes('```') ? '````' : '```';
      blocks.push(`**${label}**\n\n${fence}${lang}\n${normalizedCode}\n${fence}`);
    }
    return blocks.join('\n\n');
  };
  body = body.replace(/<CodeTabs\b[\s\S]*?tabs=\{(\[[\s\S]*?\])\}\s*\/>/g, (_m, arrSrc: string) =>
    formatTabArray(arrSrc),
  );
  body = body.replace(/<CodeTabs\b[\s\S]*?tabs=\{(\w+)\}\s*\/>/g, (_m, name: string) => {
    const arrSrc = exportedTabs.get(name);
    return arrSrc ? formatTabArray(arrSrc) : '';
  });

  const codePlaceholders: string[] = [];
  body = body.replace(/^(`{3,4})[^\n]*\n[\s\S]*?^\1[ \t]*$/gm, (block) => {
    const token = `__MIZAR_CODE_BLOCK_${codePlaceholders.length}__`;
    codePlaceholders.push(block);
    return token;
  });

  const decodeInlineHtml = (text: string): string =>
    text
      .replace(/<br\s*\/?>/gi, '\n')
      .replace(/<strong>([\s\S]*?)<\/strong>/g, '**$1**')
      .replace(/<code>([\s\S]*?)<\/code>/g, '`$1`')
      .replace(/<\/?(?:p|div)[^>]*>/g, '')
      .replace(/&lt;/g, '<')
      .replace(/&gt;/g, '>')
      .replace(/&#36;/g, '$')
      .replace(/&#123;/g, '{')
      .replace(/&#125;/g, '}');

  body = body.replace(
    /<Callout(?:\s+type="([^"]+)")?(?:\s+title="([^"]+)")?\s*>([\s\S]*?)<\/Callout>/g,
    (_m, type: string | undefined, calloutTitle: string | undefined, inner: string) => {
      const label = calloutTitle || getCalloutDefaultTitle(type || 'note', locale);
      const lines = decodeInlineHtml(inner)
        .trim()
        .split('\n')
        .map((line) => line.trim())
        .map((line) => (line ? `> ${line}` : '>'));
      return `> **${label}**\n>\n${lines.join('\n')}`;
    },
  );

  body = body.replace(/<Steps\b[^>]*>([\s\S]*?)<\/Steps>/g, (_m, inner: string) => {
    const items: string[] = [];
    let stepIdx = 0;
    for (const liMatch of inner.matchAll(/<li\b[^>]*>([\s\S]*?)<\/li>/g)) {
      stepIdx += 1;
      const text = decodeInlineHtml(liMatch[1])
        .split('\n')
        .map((line) => line.trim())
        .filter(Boolean)
        .join(' ');
      if (text) items.push(`${stepIdx}. ${text}`);
    }
    return items.join('\n');
  });

  body = decodeInlineHtml(body.replace(/<\/?CardGroup[^>]*>/g, ''));

  body = body.replace(/__MIZAR_CODE_BLOCK_(\d+)__/g, (_m, idx: string) => codePlaceholders[Number(idx)] ?? '');

  const cleaned = body.replace(/\n{3,}/g, '\n\n').trim();
  return title ? `# ${title}\n\n${cleaned}\n` : `${cleaned}\n`;
}

export function extractPlainText(
  rawBody: string,
  locale: Locale = 'zh',
): string {
  return cleanMdxToMarkdown('', rawBody, locale)
    .replace(/^#+\s*/gm, '')
    .replace(/```[\s\S]*?```/g, (block) => block.replace(/```[^\n]*/g, ''))
    .replace(/<[^>]+>/g, ' ')
    .replace(/\[([^\]]+)\]\([^)]+\)/g, '$1')
    .replace(/[`*_>|#{}]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}
