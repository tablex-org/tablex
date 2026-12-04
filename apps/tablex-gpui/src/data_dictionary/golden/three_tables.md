# Data dictionary: shop.public

- **Connection:** Shop (staging)
- **Schema:** shop.public
- **Generated:** 2026-12-02 09:30
- tablex 0.1.16

## Contents

- [`customers`](#obj-1) (Table)
- [`orders`](#obj-2) (Table)
- [`recent`](#obj-3) (View)
- [`ledger`](#obj-4) (Table)

<a id="obj-1"></a>

## `customers`

*Table* · Rows (estimate): ~1,234,567

> People who buy

**Columns**

| \# | Name | Type | Nullable | Default | PK | Comment |
|--:|---|---|---|---|---|---|
| 1 | `id` | `integer` | no | `nextval('customers_id_seq'::regclass)` | yes |  |
| 2 | `email` | `text` | no |  |  | Login \| contact |

**Keys**

- Primary key `customers_pkey`: `id`
- Unique key `customers_email_key`: `email`

**Indexes**

| Name | Columns | Unique | Method |
|---|---|---|---|
| `customers_email_key` | `email` | yes | `btree` |

<a id="obj-2"></a>

## `orders`

*Table* · Rows (estimate): ~42

**Columns**

| \# | Name | Type | Nullable | Default | PK | Comment |
|--:|---|---|---|---|---|---|
| 1 | `id` | `integer` | no | `nextval('customers_id_seq'::regclass)` | yes |  |
| 2 | `customer_id` | `integer` | no |  |  |  |
| 3 | `note` | `text` | yes |  |  | Free text.<br>Line two with \`code\` and \<b\>tags\</b\> |

**Keys**

- Primary key: `id`

**Foreign keys**

- `orders_customer_fk`: `customer_id` → `customers`(`id`) · on delete CASCADE · on update NO ACTION

**Indexes**

| Name | Columns | Unique | Method |
|---|---|---|---|
| `orders_customer_idx` | `customer_id` | no | `btree` |

<a id="obj-3"></a>

## `recent`

*View*

**Columns**

| \# | Name | Type | Nullable | Default | PK | Comment |
|--:|---|---|---|---|---|---|
| 1 | `name` | `text` | yes |  |  |  |

**Definition**

```sql
CREATE VIEW recent AS
SELECT email AS name FROM customers
```

<a id="obj-4"></a>

## `ledger`

*Table*

**Could not be read:** permission denied for table ledger

