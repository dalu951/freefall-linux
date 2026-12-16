"""Per-task purchase pre-authorization.

"Kauf das Ladekabel bei Amazon, bis 20 €" lets the ONE pay or checkout
confirmation of that task pass without the dialog, when the shop and the
price match. Everything else asks as before. Fail closed at every step:

- Source: parsed here, deterministically (regex, German and English, no
  model), only from the user's own words at task start (typed or spoken).
  Never from the screen, the page, model output or a later line. It needs a
  buy verb, a known shop (or a domain the user typed) and a cap with a
  currency; a negation, two shops or two caps mean no grant.
- Scope: one use, only a press on a pay or checkout button (never typing,
  delete, send, credentials, subscriptions, TAN or 2FA dialogs); it lives on
  the task's gate, so it ends with the task, a stop, a takeover, an error
  or a new task. Risk level "careful" never grants.
- Match at confirm time: the page's domain from a trusted source (the
  browser's own document URL via AT-SPI, never page text), registrable-domain
  match with no suffix tricks; a price visible on the button, in its dialog
  or on an order-total row, in the cap's currency, at most the cap (several
  totals: the highest). Unknown domain or no price: ask.
- Even matched it is not silent: the gate shows a notice and waits
  `COUNTDOWN_S`, and a stop in that time denies.
"""

from __future__ import annotations

import re
import unicodedata
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation
from typing import Iterable, Sequence
from urllib.parse import urlsplit

from ..commands import Command, command_element, element_dialog, element_names
from ..decide.local import readings

COUNTDOWN_S = 5.0
# Default ceiling (config preauth_max), in units of the matched currency.
DEFAULT_MAX = 25.0

# Shop names to the registrable domains they sell on. Comparison and
# voucher sites (idealo, geizhals, check24, mydealz) are left out on purpose:
# they do not sell, so a checkout there is someone else's.
SHOPS: dict[str, tuple[str, ...]] = {
    "amazon": (
        "amazon.de",
        "amazon.com",
        "amazon.co.uk",
        "amazon.fr",
        "amazon.it",
        "amazon.es",
        "amazon.nl",
        "amazon.pl",
        "amazon.se",
        "amazon.com.be",
    ),
    "ebay": ("ebay.de", "ebay.com", "ebay.co.uk", "ebay.at", "ebay.fr", "ebay.it", "ebay.es", "ebay.nl", "ebay.ch"),
    "otto": ("otto.de",),
    "mediamarkt": ("mediamarkt.de", "mediamarkt.at", "mediamarkt.nl", "mediamarkt.es"),
    "saturn": ("saturn.de", "saturn.at"),
    "zalando": ("zalando.de", "zalando.at", "zalando.ch", "zalando.fr", "zalando.nl", "zalando.it", "zalando.es"),
    "kaufland": ("kaufland.de",),
    "lidl": ("lidl.de",),
    "thalia": ("thalia.de", "thalia.at"),
    "notebooksbilliger": ("notebooksbilliger.de",),
    "alternate": ("alternate.de",),
    "conrad": ("conrad.de", "conrad.at"),
    "cyberport": ("cyberport.de",),
    "galaxus": ("galaxus.de", "galaxus.ch"),
    "dm": ("dm.de",),
    "rossmann": ("rossmann.de",),
    "ikea": ("ikea.com",),
    "tchibo": ("tchibo.de",),
    "decathlon": ("decathlon.de",),
    "bol": ("bol.com",),
}
# Spoken or typed spellings of a shop name (after casefold, spaces dropped).
SHOP_ALIASES = {"amazonde": "amazon", "nbb": "notebooksbilliger"}

_PREP = r"(?:bei|auf|über|uber|via|von|on|at|from)"
_SHOP = re.compile(rf"\b{_PREP}\s+(?:www\.)?([a-z0-9][a-z0-9.\-]*(?:\s+[a-z0-9][a-z0-9\-]*)?)", re.I)
_BUY = re.compile(
    r"\b(?:kauf|kaufe|kaufen|kauft|bestell|bestelle|bestellen|bestellt|besorg|besorge|besorgen|"
    r"buy|purchase|order|checkout|check out|get me)\b",
    re.I,
)
_NEGATION = re.compile(r"\b(?:nicht|kein|keine|keinen|nie|niemals|not|don't|dont|never|no)\b", re.I)
_CAP_WORD = (
    r"(?:bis\s+(?:zu\s+)?(?:maximal\s+)?|max(?:imal|imum)?\.?\s*|h[oö]chstens\s+|unter\s+|"
    r"up\s+to\s+|under\s+|below\s+|at\s+most\s+|no\s+more\s+than\s+|not\s+more\s+than\s+|<=?\s*)"
)
_NUM = r"\d{1,3}(?:[.,\s  ]\d{3})+(?:[.,]\d{1,2})?|\d+(?:[.,]\d{1,2})?"
_CUR_PRE = r"€|\$|£|eur\b|usd\b|us\$|gbp\b|chf\b"
_CUR_POST = r"€|\$|£|eur\b|euros?\b|usd\b|dollars?\b|gbp\b|pfund\b|pounds?\b|chf\b|franken\b"
MONEY = re.compile(
    rf"(?:(?P<pre>{_CUR_PRE})\s*(?P<n1>{_NUM})(?!\d)|(?<![\d.,])(?P<n2>{_NUM})\s*(?P<post>{_CUR_POST}))",
    re.I,
)
_CAP = re.compile(rf"{_CAP_WORD}(?P<money>(?:{_CUR_PRE})\s*(?:{_NUM})|(?:{_NUM})\s*(?:{_CUR_POST}))", re.I)
_CURRENCY = {
    "€": "EUR",
    "eur": "EUR",
    "euro": "EUR",
    "euros": "EUR",
    "$": "USD",
    "us$": "USD",
    "usd": "USD",
    "dollar": "USD",
    "dollars": "USD",
    "£": "GBP",
    "gbp": "GBP",
    "pfund": "GBP",
    "pound": "GBP",
    "pounds": "GBP",
    "chf": "CHF",
    "franken": "CHF",
}
_ARTICLES = {
    "das", "die", "den", "dem", "der", "ein", "eine", "einen", "mir", "uns", "the", "a", "an", "me", "us",
    "mal", "bitte", "please", "noch", "neue", "neuen", "neues", "new", "es", "it", "dies", "this", "that",
}  # fmt: skip
# A typed domain must name one site, not a suffix every site shares
# (co.uk) or a host for many shops (myshopify.com).
_GENERIC_SLD = {"co", "com", "org", "net", "gov", "edu", "ac", "or", "ne", "gv", "ltd", "plc", "nom"}
_SHARED_HOSTS = {
    "github.io", "myshopify.com", "herokuapp.com", "netlify.app", "vercel.app", "pages.dev", "web.app",
    "firebaseapp.com", "blogspot.com", "wixsite.com", "square.site", "azurewebsites.net", "appspot.com",
}  # fmt: skip

# Buttons that pay or check out, on every `readings()` copy of the name.
PAY_NAME = re.compile(
    r"\bkauf|kaufen\b|bestell|zahlungspflichtig|bezahl|\bzahlen\b|jetzt zahlen|zur kasse|\bkasse\b|"
    r"\bbuy\b|buy now|purchase|place (?:your |the )?order|\border\b|checkout|check out|proceed to pay|\bpay\b|pay now"
)
# Anything else a pre-authorization never covers, even next to a pay word:
# recurring payments, trials, bids, donations, transfers, deleting, sending,
# sharing, accounts and credentials.
NOT_PURCHASE = re.compile(
    r"\babo\b|abonn|subscri|spar-abo|sparabo|\bprime\b|trial|testen|probe|monatlich|monthly|jahrlich|yearly|"
    r"upgrade|\bgebot|\bbid\b|spende|donat|uberweis|transfer|leihen|\brent\b|miete|"
    r"losch|delete|entfern|remove|send|schick|teilen|share|post|publish|veroffentl|"
    r"konto|account|anmeld|login|log in|sign in|registr|passw|kennw|\bpin\b|\btan\b|2fa|code|verif|"
    r"gutschein kaufen|gift card|geschenkkarte|guthaben aufladen|top up|krypto|crypto|bitcoin"
)
# Dialog text that always asks: a TAN, a password, a one-time or 2FA code.
DIALOG_ASKS = re.compile(
    r"\btan\b|passw|kennw|\bpin\b|einmal|one[- ]time|2fa|two[- ]factor|zwei[- ]faktor|verification|"
    r"bestatigungscode|sicherheitscode|security code|\bcode\b|authenti|freigabe|losch|delete|abonn|subscri"
)
TOTAL_NAME = re.compile(
    r"gesamt|summe|\btotal\b|order total|grand total|zu zahlen|endbetrag|bestellwert|amount due|you pay|"
    r"zwischensumme|subtotal"
)
PRESS_VERBS = {"el_press", "click"}
FOCUS_PRESS_KEYS = {"return", "space"}
PRESS_ROLES = {"AXButton", "AXMenuItem", "AXLink", "button", "menuitem", "link"}
_LABEL = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")
_TLD = re.compile(r"^[a-z]{2,24}$")


@dataclass(frozen=True)
class Money:
    amount: Decimal
    currency: str  # EUR, USD, GBP, CHF

    def text(self) -> str:
        if self.currency == "EUR":
            return f"{self.amount:.2f}".replace(".", ",") + " €"
        sym = {"USD": "$", "GBP": "£"}.get(self.currency)
        return f"{sym}{self.amount:.2f}" if sym else f"{self.amount:.2f} {self.currency}"


@dataclass
class Grant:
    """What the user's own words allow: one purchase at `shop` up to `cap`."""

    shop: str
    domains: tuple[str, ...]
    cap: Money
    item: str = ""
    used: bool = False
    # Why it ended without use (stop, error, task end); "" while it is open.
    ended: str = ""

    @property
    def open(self) -> bool:
        return not self.used and not self.ended

    def audit(self) -> dict:
        """What the audit log keeps: no page text, no card data."""
        return dict(shop=self.shop, domains=list(self.domains), cap=self.cap.text(), item=self.item[:60])


@dataclass(frozen=True)
class Match:
    domain: str
    price: Money

    def notice(self, grant: Grant, seconds: float = COUNTDOWN_S) -> str:
        what = grant.item or "den Artikel"
        return (
            f"Kaufe {what} für {self.price.text()} bei {self.domain} — {seconds:.0f} s zum Abbrechen (Stopp / Esc Esc)"
        )


def _norm(text: str) -> str:
    return unicodedata.normalize("NFKC", text).casefold()


def parse_number(s: str) -> Decimal | None:
    """Locale-aware: 1.299,00 / 1,299.00 / 17,99 / 19.99 / 1 299,00. A lone
    separator before exactly three digits groups thousands (1.299 = 1299);
    before one or two it is the decimal point."""
    s = re.sub(r"[\s  ]", " ", s.strip())
    if " " in s:
        head, _, tail = s.rpartition(" ")
        if not re.fullmatch(r"\d{3}(?:[.,]\d{1,2})?", tail):
            return None
        s = head.replace(" ", "") + tail
    seps = [c for c in s if c in ".,"]
    if not seps:
        digits, dec = s, ""
    elif len(set(seps)) == 2:
        last = max(s.rfind("."), s.rfind(","))
        if s.count(s[last]) != 1:
            return None
        digits, dec = re.sub(r"[.,]", "", s[:last]), s[last + 1 :]
    else:
        parts = s.split(seps[0])
        if len(parts) > 2 or len(parts[-1]) == 3:
            if not all(len(p) == 3 for p in parts[1:]):
                return None
            digits, dec = "".join(parts), ""
        else:
            digits, dec = parts[0], parts[1]
    if not digits.isdigit() or (dec and not dec.isdigit()) or len(dec) > 2:
        return None
    try:
        return Decimal(f"{digits}.{dec or '0'}")
    except InvalidOperation:
        return None


def parse_amounts(text: str) -> list[Money]:
    """Every amount with a currency in `text`, in order."""
    out = []
    for m in MONEY.finditer(_norm(text)):
        cur = (m.group("pre") or m.group("post") or "").lower()
        n = parse_number(m.group("n1") or m.group("n2") or "")
        currency = _CURRENCY.get(cur)
        if n is not None and currency:
            out.append(Money(n, currency))
    return out


def valid_domain(host: str) -> bool:
    """A plain ASCII DNS name with a letter TLD: no punycode (xn--), no
    trailing dot, no IP address, no user info or port."""
    if not host or len(host) > 253 or not host.isascii() or host != host.lower():
        return False
    labels = host.split(".")
    if len(labels) < 2 or not _TLD.match(labels[-1]):
        return False
    return all(_LABEL.match(lab) and not lab.startswith("xn--") for lab in labels)


def domain_matches(host: str, domains: Iterable[str]) -> str | None:
    """The allowed registrable domain `host` belongs to, or None.
    www.amazon.de -> amazon.de; amazon.de.evil.com, evilamazon.de and
    xn--mazon-3ve.de (punycode) do not match."""
    host = (host or "").lower()
    if not valid_domain(host):
        return None
    for d in domains:
        if host == d or host.endswith("." + d):
            return d
    return None


def url_host(url: str) -> str | None:
    """The host of an https URL, or None (other schemes, user info, junk)."""
    try:
        parts = urlsplit(url.strip())
        host = parts.hostname
        _ = parts.port  # raises on a bad port
    except ValueError:
        return None
    if parts.scheme != "https" or not host or "@" in parts.netloc:
        return None
    return host


def _shop(token: str) -> tuple[str, tuple[str, ...]] | None:
    """A shop word or a typed domain to (shop, allowed domains)."""
    token = token.strip(".-").lower()
    if "." in token:
        host = token.removeprefix("www.")
        labels = host.split(".")
        if not valid_domain(host) or host in _SHARED_HOSTS or (len(labels) == 2 and labels[0] in _GENERIC_SLD):
            return None
        # A typed amazon.de still allows only amazon.de, not every Amazon.
        return host, (host,)
    key = SHOP_ALIASES.get(token, token)
    return (key, SHOPS[key]) if key in SHOPS else None


def parse_grant(text: str) -> Grant | None:
    """The pre-authorization in the user's own task text, or None. Needs a buy
    verb, exactly one shop (a known name or a typed domain) and exactly one
    cap with a currency. Any negation word, a second shop or a second cap: None."""
    if not isinstance(text, str) or not text.strip() or len(text) > 500:
        return None
    t = _norm(text)
    if not t.isascii() and any(unicodedata.category(c) == "Cf" for c in t):
        return None  # zero-width or direction characters: not plain words
    # "no more than 20 €" is a cap, not a negation.
    if not _BUY.search(t) or _NEGATION.search(_CAP.sub(" ", t)):
        return None
    shops: dict[str, tuple[str, ...]] = {}
    for m in _SHOP.finditer(t):
        words = [w.rstrip(",;:!?") for w in m.group(1).split()]
        # "Media Markt" as mediamarkt, else the first word alone (a typed
        # domain is never joined with the next word).
        joined = ["".join(words)] if len(words) > 1 and "." not in words[0] else []
        for cand in joined + [words[0]]:
            hit = _shop(cand)
            if hit:
                shops[hit[0]] = hit[1]
                break
    if len(shops) != 1:
        return None
    shop, domains = next(iter(shops.items()))
    # Any other shop named anywhere ("bei Amazon oder Otto"): ambiguous.
    for key, known in SHOPS.items():
        if re.search(rf"\b{key}\b", t.replace("media markt", "mediamarkt")) and not set(domains) <= set(known):
            return None
    caps = {(c.amount, c.currency) for m in _CAP.finditer(t) for c in parse_amounts(m.group("money"))}
    if len(caps) != 1:
        return None
    amount, currency = next(iter(caps))
    if amount <= 0:
        return None
    return Grant(shop=shop, domains=domains, cap=Money(amount, currency), item=_item(t))


def _item(t: str) -> str:
    """The words after the buy verb, up to the shop or the cap: informative
    only (the notice), never matched."""
    m = _BUY.search(t)
    if not m:
        return ""
    rest = re.split(rf"\b{_PREP}\b|{_CAP_WORD}|[,.;!?]", t[m.end() :], maxsplit=1)[0]
    words = [w for w in re.findall(r"[^\W\d_][\w-]*", rest) if w not in _ARTICLES]
    return " ".join(words[:4])[:40]


# ------------------------------------------------------------ confirm time


def _names_match(pattern: re.Pattern, texts: Iterable[str]) -> bool:
    return any(pattern.search(r) for t in texts for r in readings(t))


def press_target(cmd: Command, targets: Sequence[dict]) -> dict | None:
    """The one button the line presses, or None: `press #N`, a pixel click
    on one element, or Return/Space on one focused element. Typing, drags,
    holds and chords never qualify."""
    if cmd.verb == "press":
        keys = set(cmd.args.get("keys") or ())
        if not keys or not keys <= FOCUS_PRESS_KEYS:
            return None
    elif cmd.verb not in PRESS_VERBS:
        return None
    el = command_element(cmd)
    els = [el] if el else [t for t in targets if isinstance(t, dict)]
    if len(els) != 1:
        return None
    el = els[0]
    return el if str(el.get("role") or "") in PRESS_ROLES else None


def is_purchase_press(el: dict) -> str:
    """Why this button is not a plain pay/checkout press ("" when it is)."""
    names = element_names(el)
    if not names or not _names_match(PAY_NAME, names):
        return "not a pay or checkout button"
    if _names_match(NOT_PURCHASE, names):
        return "a subscription, account, credential or other non-purchase button"
    dialog = element_dialog(el)
    if dialog and _names_match(DIALOG_ASKS, [dialog]):
        return "the dialog asks for a TAN, code, password or another approval"
    return ""


def _centre_y(el: dict) -> float:
    return float(el.get("y", 0)) + float(el.get("h", 0)) / 2


def visible_prices(el: dict, table: Iterable[dict] = ()) -> list[Money]:
    """Amounts on the button, in its dialog, and on order-total rows of the
    element table: a row whose name says total, plus the elements to its
    right on the same line (Gesamtsumme | 17,99 €)."""
    texts = list(element_names(el)) + [element_dialog(el)]
    rows = [e for e in table if isinstance(e, dict)]
    for e in rows:
        names = element_names(e) + ([e["value"]] if isinstance(e.get("value"), str) else [])
        if not _names_match(TOTAL_NAME, names):
            continue
        texts += names
        cy, h, x = _centre_y(e), max(float(e.get("h", 0)), 1.0), float(e.get("x", 0))
        for o in rows:
            if o is e or float(o.get("x", 0)) <= x or abs(_centre_y(o) - cy) > h / 2 + 2:
                continue
            texts += element_names(o) + ([o["value"]] if isinstance(o.get("value"), str) else [])
    out: list[Money] = []
    for t in texts:
        if t:
            out += parse_amounts(t)
    return out


def effective_cap(grant: Grant, ceiling: float) -> Money:
    """min(the task's cap, the user's ceiling), in the task's currency."""
    try:
        top = Decimal(str(ceiling))
    except InvalidOperation:
        top = Decimal(0)
    if not top.is_finite() or top < 0:
        top = Decimal(0)
    return Money(min(grant.cap.amount, top), grant.cap.currency)


def match(
    grant: Grant | None,
    cmd: Command,
    targets: Sequence[dict],
    url: str | None,
    table: Iterable[dict] = (),
    ceiling: float = DEFAULT_MAX,
) -> Match | str:
    """A Match when the grant covers this confirmation, else why not. The
    price must be at most min(the task's cap, `ceiling`)."""
    if grant is None:
        return "no pre-authorization"
    if not grant.open:
        return "pre-authorization already used" if grant.used else f"pre-authorization ended ({grant.ended})"
    el = press_target(cmd, targets)
    if el is None:
        return "not a single button press"
    why = is_purchase_press(el)
    if why:
        return why
    host = url_host(url) if url else None
    if host is None:
        return "the page's domain is unknown"
    domain = domain_matches(host, grant.domains)
    if domain is None:
        return f"domain {host} is not {grant.shop}"
    prices = visible_prices(el, table)
    if not prices:
        return "no price visible on the button or the order total"
    if any(p.currency != grant.cap.currency for p in prices):
        return "a price in another currency"
    top = max(p.amount for p in prices)
    cap = effective_cap(grant, ceiling)
    if cap.amount <= 0:
        return "pre-authorization is off (preauth_max 0)"
    if top > cap.amount:
        return f"price {Money(top, grant.cap.currency).text()} is above the cap {cap.text()}"
    return Match(domain=host, price=Money(top, grant.cap.currency))


def trusted_url(table: Iterable[dict]) -> str | None:
    """The page URL from the browser's own document nodes in the target app's
    element table (role "document": on Linux an AT-SPI document-web node whose
    value the client read from the browser's DocURL; page text cannot make
    one). The top-level page is the largest document (a frame sits inside
    it). Its URL must be https; a tie between two hosts (a page filling the
    view with a shop's frame) or no document at all: None."""
    best_area, best = -1.0, []
    for e in table:
        if not isinstance(e, dict) or e.get("role") != "document":
            continue
        v = e.get("value")
        url = v if isinstance(v, str) and url_host(v) else None
        area = float(e.get("w", 0)) * float(e.get("h", 0))
        if area > best_area:
            best_area, best = area, [url]
        elif area == best_area:
            best.append(url)
    if not best or best[0] is None:
        return None
    hosts = {url_host(u) if u else None for u in best}
    return best[0] if len(hosts) == 1 else None
