// Shared scroll helper for the admin console's single persistent scroll
// container (<main class="admin-scroll"> in Layout.tsx). Layout resets this
// to the top on route changes, but in-page pagination (e.g. Usage.tsx's
// grouped-summary pager) doesn't change the route, so callers that page
// content in place must reset the scroll position themselves.
export function scrollMainToTop() {
  document
    .querySelector("main.admin-scroll")
    ?.scrollTo({ top: 0, left: 0, behavior: "instant" as ScrollBehavior });
}
