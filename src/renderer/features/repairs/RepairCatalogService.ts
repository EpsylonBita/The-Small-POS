import {
  productCatalogService,
  type BarcodeScanResult,
  type Product,
  type ProductVariant,
} from '../../services/ProductCatalogService'
import { servicesService, type Service } from '../../services/ServicesService'
import {
  resolveOrderVatLinePolicy,
  type GreeceOrderVatSettings,
} from '../../../../../shared/services/GreeceOrderVat'
import { resolveVatCategoryRate } from '../../../../../shared/services/GreeceVatService'

export type RepairCatalogKind = 'part' | 'labour'

export interface RepairCatalogItem {
  key: string
  kind: RepairCatalogKind
  retailProductId: string | null
  retailVariantId: string | null
  serviceId: string | null
  nameSnapshot: string
  skuSnapshot: string | null
  description: string | null
  unitCostSnapshot: number | null
  unitPriceSnapshot: number
  vatRateSnapshot: number | null
}

export interface RepairCatalogSearchInput {
  organizationId: string
  branchId: string
  kind: RepairCatalogKind
  query: string
  /** The branch VAT profile this till holds (`readBranchVatSettings`). */
  vatSettings?: GreeceOrderVatSettings | null
}

export interface RepairCatalogBarcodeInput {
  organizationId: string
  branchId: string
  barcode: string
  vatSettings?: GreeceOrderVatSettings | null
}

interface ProductCatalogDependency {
  setContext(branchId: string, organizationId: string): void
  fetchProducts(filters: { searchTerm: string; activeOnly: true }): Promise<Product[]>
  fetchBarcodeScanResult(barcode: string): Promise<BarcodeScanResult | null>
  fetchProductVariants(productId: string): Promise<ProductVariant[]>
}

interface ServiceCatalogDependency {
  setContext(branchId: string, organizationId: string): void
  fetchServices(filters: { searchTerm: string; activeFilter: true }): Promise<Service[]>
}

function canonicalUuid(value: unknown): string | null {
  if (typeof value !== 'string') return null
  const normalized = value.trim().toLowerCase()
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(normalized)
    && normalized === value
    ? normalized
    : null
}

function safeMoney(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null
}

function productInScope(product: Product, organizationId: string, branchId: string): boolean {
  return canonicalUuid(product.id) !== null
    && product.organizationId === organizationId
    && (!product.branchId || product.branchId === branchId)
    && product.isActive === true
    && typeof product.name === 'string'
    && product.name.trim().length > 0
    && safeMoney(product.price) !== null
}

function variantInScope(variant: ProductVariant, productId: string, productPrice: number): boolean {
  const adjustedPrice = productPrice + variant.priceAdjustment
  return canonicalUuid(variant.id) !== null
    && variant.productId === productId
    && variant.isActive === true
    && typeof variant.name === 'string'
    && variant.name.trim().length > 0
    && typeof variant.priceAdjustment === 'number'
    && Number.isFinite(variant.priceAdjustment)
    && safeMoney(adjustedPrice) !== null
}

// Repair simulation #153 (03/12/2026): a line's rate follows the same branch policy as an order line
// (its own category, else the class or branch default; 0 % when the branch is not VAT-registered).
// Labour from the service catalogue had no rate at all, so «Add line» stayed disabled without a word.
export function repairCatalogVatRate(
  code: string | null | undefined,
  vatClass: string | null | undefined,
  vatSettings: GreeceOrderVatSettings | null | undefined,
): number {
  const policy = resolveOrderVatLinePolicy(vatSettings ?? null)
  const category = policy.itemCategory(code ?? null, vatClass ?? null)
  return resolveVatCategoryRate(category, policy.country, policy.vatRegionProfile).rate
}

function projectProduct(
  product: Product,
  variant: ProductVariant | null = null,
  vatSettings: GreeceOrderVatSettings | null = null,
): RepairCatalogItem {
  const price = product.price + (variant?.priceAdjustment ?? 0)
  const explicitVatRate = repairCatalogVatRate(product.vatCategoryCode, product.vatClass, vatSettings)
  return {
    key: variant ? `${product.id}:${variant.id}` : product.id,
    kind: 'part',
    retailProductId: product.id,
    retailVariantId: variant?.id ?? null,
    serviceId: null,
    nameSnapshot: variant ? `${product.name.trim()} — ${variant.name.trim()}` : product.name.trim(),
    skuSnapshot: (variant?.sku || product.sku || '').trim() || null,
    description: product.description?.trim() || null,
    unitCostSnapshot: safeMoney(product.cost),
    unitPriceSnapshot: price,
    vatRateSnapshot: explicitVatRate,
  }
}

function projectService(
  service: Service,
  organizationId: string,
  branchId: string,
  vatSettings: GreeceOrderVatSettings | null = null,
): RepairCatalogItem | null {
  if (canonicalUuid(service.id) === null
    || service.organizationId !== organizationId
    || service.branchId !== branchId
    || service.isActive !== true
    || typeof service.name !== 'string'
    || !service.name.trim()
    || safeMoney(service.price) === null) {
    return null
  }
  return {
    key: service.id,
    kind: 'labour',
    retailProductId: null,
    retailVariantId: null,
    serviceId: service.id,
    nameSnapshot: service.name.trim(),
    skuSnapshot: null,
    description: service.description?.trim() || null,
    unitCostSnapshot: null,
    unitPriceSnapshot: service.price,
    vatRateSnapshot: repairCatalogVatRate(service.vatCategoryCode, service.vatClass, vatSettings),
  }
}

export class RepairCatalogService {
  constructor(
    private readonly products: ProductCatalogDependency = productCatalogService,
    private readonly services: ServiceCatalogDependency = servicesService,
  ) {}

  async search(input: RepairCatalogSearchInput): Promise<RepairCatalogItem[]> {
    const organizationId = canonicalUuid(input.organizationId)
    const branchId = canonicalUuid(input.branchId)
    const query = input.query.trim()
    if (!organizationId || !branchId || !query || query.length > 120) return []

    if (input.kind === 'part') {
      this.products.setContext(branchId, organizationId)
      const products = await this.products.fetchProducts({ searchTerm: query, activeOnly: true })
      return products.flatMap((product) => {
        if (!productInScope(product, organizationId, branchId)) return []
        const variants = (product.variants ?? [])
          .filter((variant) => variantInScope(variant, product.id, product.price))
          .map((variant) => projectProduct(product, variant, input.vatSettings ?? null))
        return [projectProduct(product, null, input.vatSettings ?? null), ...variants]
      })
    }

    this.services.setContext(branchId, organizationId)
    const services = await this.services.fetchServices({ searchTerm: query, activeFilter: true })
    return services.flatMap((service) => {
      const projected = projectService(service, organizationId, branchId, input.vatSettings ?? null)
      return projected ? [projected] : []
    })
  }

  async lookupBarcode(input: RepairCatalogBarcodeInput): Promise<RepairCatalogItem | null> {
    const organizationId = canonicalUuid(input.organizationId)
    const branchId = canonicalUuid(input.branchId)
    const barcode = input.barcode.trim()
    if (!organizationId || !branchId || !barcode || barcode.length > 128) return null

    this.products.setContext(branchId, organizationId)
    const scan = await this.products.fetchBarcodeScanResult(barcode)
    if (!scan || !productInScope(scan.product, organizationId, branchId)) return null
    if (!scan.variantId) return projectProduct(scan.product, null, input.vatSettings ?? null)

    const variantId = canonicalUuid(scan.variantId)
    if (!variantId) return null
    const variants = await this.products.fetchProductVariants(scan.product.id)
    const variant = variants.find((candidate) => candidate.id === variantId
      && variantInScope(candidate, scan.product.id, scan.product.price))
    return variant ? projectProduct(scan.product, variant, input.vatSettings ?? null) : null
  }
}

export const repairCatalogService = new RepairCatalogService()
