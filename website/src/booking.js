// Keep a real booking link for browsers without JavaScript or the embed.
const founder = document.querySelector("#founders");
let loading = false;
founder.addEventListener("click", (event) => {
  if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  if (loading) return;
  const namespace = "founder-call";
  const showCalendar = () =>
    window.Cal.ns[namespace]("modal", {
      calLink: founder.pathname.slice(1),
      config: { layout: "month_view", useSlotsViewOnSmallScreen: "true" },
    });
  if (window.Cal?.ns?.[namespace]) return showCalendar();
  loading = true;
  founder.setAttribute("aria-busy", "true");
  // Cal’s embed bootstrap queues the first modal request while its script loads.
  (function (C, A, L) {
    let p = function (a, ar) {
      a.q.push(ar);
    };
    let d = C.document;
    C.Cal =
      C.Cal ||
      function () {
        let cal = C.Cal;
        let ar = arguments;
        if (!cal.loaded) {
          cal.ns = {};
          cal.q = cal.q || [];
          const script = d.createElement("script");
          script.src = A;
          script.onerror = () => location.assign(founder.href);
          script.onload = () => {
            loading = false;
            founder.removeAttribute("aria-busy");
          };
          d.head.appendChild(script);
          cal.loaded = true;
        }
        if (ar[0] === L) {
          const api = function () {
            p(api, arguments);
          };
          const namespace = ar[1];
          api.q = api.q || [];
          if (typeof namespace === "string") {
            cal.ns[namespace] = cal.ns[namespace] || api;
            p(cal.ns[namespace], ar);
            p(cal, ["initNamespace", namespace]);
          } else p(cal, ar);
          return;
        }
        p(cal, ar);
      };
  })(window, "https://app.cal.com/embed/embed.js", "init");
  window.Cal("init", namespace, { origin: "https://app.cal.com" });
  window.Cal.ns[namespace]("ui", {
    hideEventTypeDetails: false,
    layout: "month_view",
  });
  showCalendar();
});
