/**
 * Schema.org JSON-LD builders and canonical SEO constants for NimShop.
 *
 * Every builder returns a plain JSON-serializable object conforming to
 * https://schema.org so pages can pass either a single schema or an array
 * of schemas to `Base.astro`'s `jsonLd` prop.
 */

export const SITE_NAME = 'NimShop';
export const SITE_URL = 'https://shop.nimiqbase.com';
export const LOGO_URL = `${SITE_URL}/img/icon-512.png`;
export const SOCIAL_IMAGE_URL = `${SITE_URL}/img/social-share.png?v=nim-social-1`;
export const CONTACT_EMAIL = 'support@nimiqbase.com';
export const GITHUB_URL = 'https://github.com/emrealt34/nimiqshop';

export const SUPPORTED_LANGUAGES = ['en', 'es', 'de', 'fr', 'pt', 'tr'] as const;

export type JsonLdNode = Record<string, unknown>;

export interface FaqItem {
  question: string;
  answer: string;
}

export interface BreadcrumbItem {
  name: string;
  url: string;
}

function toAbsoluteUrl(urlOrPath: string): string {
  if (/^https?:\/\//i.test(urlOrPath)) return urlOrPath;
  const normalized = urlOrPath.startsWith('/') ? urlOrPath : `/${urlOrPath}`;
  return `${SITE_URL}${normalized}`;
}

/**
 * Organization structured data for NimShop.
 */
export function organizationSchema(): JsonLdNode {
  return {
    '@context': 'https://schema.org',
    '@type': 'Organization',
    '@id': `${SITE_URL}/#organization`,
    name: SITE_NAME,
    alternateName: 'NimiqBase Shop',
    url: SITE_URL,
    logo: {
      '@type': 'ImageObject',
      url: LOGO_URL,
      width: 512,
      height: 512,
    },
    image: SOCIAL_IMAGE_URL,
    email: CONTACT_EMAIL,
    sameAs: [
      GITHUB_URL,
      'https://nimiqbase.com',
    ],
    contactPoint: {
      '@type': 'ContactPoint',
      contactType: 'customer support',
      email: CONTACT_EMAIL,
      url: `${SITE_URL}/support`,
      availableLanguage: [...SUPPORTED_LANGUAGES],
    },
  };
}

/**
 * WebSite structured data with SearchAction for Google Sitelinks Searchbox.
 */
export function websiteSchema(): JsonLdNode {
  return {
    '@context': 'https://schema.org',
    '@type': 'WebSite',
    '@id': `${SITE_URL}/#website`,
    name: SITE_NAME,
    url: SITE_URL,
    publisher: {
      '@id': `${SITE_URL}/#organization`,
    },
    inLanguage: [...SUPPORTED_LANGUAGES],
    potentialAction: {
      '@type': 'SearchAction',
      target: {
        '@type': 'EntryPoint',
        urlTemplate: `${SITE_URL}/?q={search_term_string}`,
      },
      'query-input': 'required name=search_term_string',
    },
  };
}

/**
 * OnlineStore / Store structured data describing NimShop's non-custodial
 * NIM & Bitcoin Lightning digital goods storefront across 150+ countries.
 */
export function onlineStoreSchema(): JsonLdNode {
  return {
    '@context': 'https://schema.org',
    '@type': ['OnlineStore', 'Store'],
    '@id': `${SITE_URL}/#store`,
    name: SITE_NAME,
    url: `${SITE_URL}/`,
    image: SOCIAL_IMAGE_URL,
    logo: LOGO_URL,
    description:
      'Non-custodial crypto storefront accepting NIM (Nimiq) and Bitcoin Lightning for instant digital gift cards, mobile top-ups, and travel eSIMs across 150+ countries.',
    paymentAccepted: 'NIM (Nimiq), Bitcoin Lightning (BTC)',
    currenciesAccepted: 'NIM, BTC',
    priceRange: '$',
    areaServed: 'Worldwide (150+ countries)',
    parentOrganization: {
      '@id': `${SITE_URL}/#organization`,
    },
    sameAs: [GITHUB_URL],
    hasOfferCatalog: {
      '@type': 'OfferCatalog',
      name: 'NimShop Digital Catalog',
      itemListElement: [
        {
          '@type': 'OfferCatalog',
          name: 'Digital Gift Cards',
          description: 'Instant digital gift cards from global retail, gaming, entertainment, and food brands across 150+ countries.',
        },
        {
          '@type': 'OfferCatalog',
          name: 'Mobile Top-Ups',
          description: 'Prepaid mobile airtime and data refills delivered directly to carrier numbers worldwide.',
        },
        {
          '@type': 'OfferCatalog',
          name: 'Travel eSIMs',
          description: 'Instant international mobile data eSIM plans for travelers across 150+ destinations.',
        },
      ],
    },
  };
}

/**
 * FAQPage structured data for rich snippets on the homepage and support page.
 */
export function faqSchema(items: readonly FaqItem[]): JsonLdNode {
  return {
    '@context': 'https://schema.org',
    '@type': 'FAQPage',
    mainEntity: items.map((item) => ({
      '@type': 'Question',
      name: item.question,
      acceptedAnswer: {
        '@type': 'Answer',
        text: item.answer,
      },
    })),
  };
}

/**
 * BreadcrumbList structured data for inner public pages.
 */
export function breadcrumbSchema(items: readonly BreadcrumbItem[]): JsonLdNode {
  return {
    '@context': 'https://schema.org',
    '@type': 'BreadcrumbList',
    itemListElement: items.map((item, index) => ({
      '@type': 'ListItem',
      position: index + 1,
      name: item.name,
      item: toAbsoluteUrl(item.url),
    })),
  };
}

/**
 * Core FAQs for the NimShop homepage rich snippet.
 */
export const HOME_FAQS: readonly FaqItem[] = [
  {
    question: 'What can I buy on NimShop with NIM or Bitcoin Lightning?',
    answer:
      'NimShop lets you buy instant digital gift cards, prepaid mobile top-ups, and international travel eSIMs across 150+ countries using NIM via Nimiq Pay or Bitcoin Lightning, with no internal account balance required.',
  },
  {
    question: 'How fast are digital gift cards, top-ups, and eSIMs delivered?',
    answer:
      'Orders are fulfilled directly by CryptoRefills once your on-chain NIM or Bitcoin Lightning payment confirms. Digital gift cards and eSIMs are emailed to your delivery address within minutes.',
  },
  {
    question: 'Do I earn NIM cashback on NimShop orders?',
    answer:
      'Yes. Eligible fulfilled orders earn automatic NIM cashback sent directly to your checkout wallet (or to the Nimiq burn address if you opt to burn), with higher tiers available for NIM stakers.',
  },
  {
    question: 'Can I track my order without creating an account?',
    answer:
      'Yes. Every order has a public tracking page at shop.nimiqbase.com/track where you can paste your order ID to view live payment, supplier fulfillment, and delivery status without signing in.',
  },
];

/**
 * Support & Help Center FAQs matching the visible items on /support.
 */
export const SUPPORT_FAQS: readonly FaqItem[] = [
  {
    question: 'My code is not working — what do I do?',
    answer:
      'Gift cards are generated and emailed directly by CryptoRefills, our supplier — not by this shop. Email CryptoRefills support from the exact address the gift card was delivered to (check your spam or junk folder first). Include your order ID and the product name so they can verify delivery and re-issue a working code.',
  },
  {
    question: 'I never received the gift card email',
    answer:
      'The card goes to the delivery email you entered at checkout, which may differ from your contact email. Digital cards usually arrive within a few minutes. Search your inbox and spam folder for CryptoRefills, and if it is missing, email CryptoRefills support from that address with your order ID.',
  },
  {
    question: 'How do refunds, replacements and cancellations work?',
    answer:
      'CryptoRefills is the merchant of record for every purchase: the card, the invoice, and the after-sales process are theirs. Refunds, cancellations, and code replacements are handled exclusively by CryptoRefills. Route your request from the email address the gift card was sent to.',
  },
  {
    question: 'Where can I track my order?',
    answer:
      'Every order has a public tracking page with no login needed. Open Track order at shop.nimiqbase.com/track and paste your order ID to see the live lifecycle from payment to supplier purchase and delivery. When signed in, your orders list shows the same statuses with payment details.',
  },
  {
    question: 'I paid, but the order still says awaiting payment',
    answer:
      'Payments are verified on-chain, so a block or two of confirmation is normal before the order moves to processing. If your wallet shows the transfer as settled after 30 minutes, reopen the order from your orders list to refresh its status before contacting support with the transaction hash.',
  },
  {
    question: 'When is my cashback paid?',
    answer:
      'Cashback is credited after CryptoRefills marks your order fulfilled, never before the card is delivered. It is paid in NIM to the wallet used at checkout, or sent to the Nimiq burn wallet if you chose to burn it. Live amounts appear on the Cashback page.',
  },
  {
    question: 'Am I looking at a duplicate charge or two orders for one cart?',
    answer:
      'A payment that fails validation never creates a supplier order, and the shop refuses a second live order for the same cart. If your wallet shows two settled payments, email CryptoRefills with both order IDs so they can reconcile and refund any duplicate.',
  },
  {
    question: 'Why does my balance show 0 when my NIM is in an HTLC?',
    answer:
      'The lookup reads only the exact address you query on the network currently active in Nimiq Pay. NIM locked in an HTLC or vesting contract sits at the contract address rather than your wallet address, so your wallet address can correctly report 0. For a failed swap, use the original wallet or service official recovery process and never send extra funds to release it.',
  },
];
