# Google: YouTube and Google Business Profile

## 1. Project and APIs

console.cloud.google.com → create a project (or reuse one) → **APIs & Services → Library**: enable **YouTube Data API v3** (and **My Business Business Information API** / **Business Profile Performance API** for Google Business Profile).

## 2. OAuth consent screen (Google Auth Platform)

- **Branding**: app name, support email, logo, home page `$SIAR_PUBLIC_URL`, privacy policy `$SIAR_PUBLIC_URL/privacy`, terms `$SIAR_PUBLIC_URL/terms`, and your domain under **Authorized domains**.
- **Data access**: add `youtube.upload`, `youtube.readonly`, `youtube.force-ssl` (and `business.manage` for Business Profile).
- **Audience**: External. In **Testing** mode only listed test users can connect and refresh tokens expire after 7 days, so **Publish app** to production. Unverified apps show a warning screen to you; click through it for your own channels.

Google verifies the app's branding (home page, privacy policy, domain ownership in Search Console) before the logo and name appear on the consent screen.

## 3. OAuth client

**Clients → Create client → Web application**, authorized redirect URIs:

```
$SIAR_PUBLIC_URL/oauth/youtube/callback
$SIAR_PUBLIC_URL/oauth/google-business/callback
```

`.env`: `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`. Then `connect_account` platform `youtube`, and pick the channel (a Google account with several channels or brand accounts asks which one).

## 4. Uploads and the YouTube API audit

Since 2 November 2026 Google no longer forces uploads from unaudited API projects to private (see the [API revision history](https://developers.google.com/youtube/v3/revision_history), 2 November 2026 entry, which reverses the July 2020 policy). A video takes the privacy you set (`public`, `unlisted` or `private`) and defaults to public; a few creator accounts may still default to private, per YouTube's Help Center. Verified on siar with an unlisted upload on 2026-12-08.

The audit and quota extension form (support.google.com/youtube/contact/yt_api_form) is now only for asking for more quota. Google closed siar's 2026-11-16 compliance review without a verdict, so that is the form to use if you hit the limit.

## 5. Quota

The default quota is 10,000 units a day, and uploads are by far the most expensive call (check the current cost per method in Google's quota calculator). The quota request form is where you ask for more.
