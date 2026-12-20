/**
 * The shape of a postal address, modeled after the OIDC `address` claim
 * (https://openid.net/specs/openid-connect-core-1_0.html#AddressClaim) and schema.org's
 * `PostalAddress`.
 */
export type AddressShape = {
  /** The street address, which may be multiple lines separated by newlines. */
  streetAddress?: string | null;
  /** City or town. */
  locality?: string | null;
  /** State, province, prefecture or region. */
  region?: string | null;
  /** Postal or zip code. */
  postalCode?: string | null;
  /** ISO 3166-1 alpha-2 country code. */
  countryCode?: string | null;
};
