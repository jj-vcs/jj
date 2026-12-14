import { defineRouteMiddleware } from '@astrojs/starlight/route-data';

/**
 * Point the canonical URL of every page to its `latest` version, so search
 * engines index that instead of a pinned version.
 */
export const onRequest = defineRouteMiddleware(({ locals }) => {
  for (const { tag, attrs } of locals.starlightRoute.head) {
    if (tag === 'link' && attrs?.rel === 'canonical') {
      attrs.href = toLatest(attrs.href as string);
    }
  }
});

function toLatest(href: string): string {
  const url = new URL(href);
  const base = import.meta.env.BASE_URL.replace(/\/$/, '');
  url.pathname = '/latest' + url.pathname.slice(base.length);
  return url.href;
}
