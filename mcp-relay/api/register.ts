import type { VercelRequest, VercelResponse } from '@vercel/node';
// Do not expose the old unauthenticated URL registration/forwarding interface.
export default function handler(_req: VercelRequest,res: VercelResponse) {
  res.status(410).json({ok:false,error:'Legacy tunnel registration retired. Upgrade MobileStudio to v1.0.9.'});
}
