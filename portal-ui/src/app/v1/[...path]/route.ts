import { NextRequest } from 'next/server';
import { proxyToGateway } from '@/lib/serverProxy';

export const dynamic = 'force-dynamic';
export const runtime = 'nodejs';

export async function GET(req: NextRequest) { return proxyToGateway(req); }
export async function POST(req: NextRequest) { return proxyToGateway(req); }
export async function PUT(req: NextRequest) { return proxyToGateway(req); }
export async function PATCH(req: NextRequest) { return proxyToGateway(req); }
export async function DELETE(req: NextRequest) { return proxyToGateway(req); }
export async function OPTIONS(req: NextRequest) { return proxyToGateway(req); }
