/**
 * A postal address, shaped like the OIDC `address` claim, so you can pass
 * that claim to `parseAddressInput` as is.
 */
export type AddressShape = {
  /** The street address. Separate lines with `\n`. */
  streetAddress?: string | null;

  /** City or town. */
  locality?: string | null;

  /** State, province, prefecture or region. */
  region?: string | null;

  /** Postal or zip code. */
  postalCode?: string | null;

  /** The two-letter country code, like `"DE"`. */
  countryCode?: string | null;
};
