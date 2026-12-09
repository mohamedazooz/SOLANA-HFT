# Code blocks: core-formulas

- **Source:** https://docs.meteora.ag/core-products/dlmm/formulas.md
- **Fetched:** 2026-12-08
- **Blocks:** 40

Narrative and tables: open the source URL. KB math: `02`–`04` in parent directory.

## Block 1 (`math theme={"system"}`)

```math theme={"system"}
P_i = \left(1 + \frac{\text{bin step}}{10{,}000}\right)^i
```

## Block 2 (`math theme={"system"}`)

```math theme={"system"}
L = P \cdot x + y
```

## Block 3 (`math theme={"system"}`)

```math theme={"system"}
\text{amount out}_Y = \left\lfloor \text{amount in}_X \cdot P \right\rfloor
```

## Block 4 (`math theme={"system"}`)

```math theme={"system"}
\text{amount out}_X = \left\lfloor \frac{\text{amount in}_Y}{P} \right\rfloor
```

## Block 5 (`math theme={"system"}`)

```math theme={"system"}
\text{amount in}_X = \left\lceil \frac{\text{amount out}_Y}{P} \right\rceil
```

## Block 6 (`math theme={"system"}`)

```math theme={"system"}
\text{amount in}_Y = \left\lceil \text{amount out}_X \cdot P \right\rceil
```

## Block 7 (`math theme={"system"}`)

```math theme={"system"}
\text{total fee rate} = \min(\text{base fee rate} + \text{variable fee rate}, \text{MAX\_FEE\_RATE})
```

## Block 8 (`math theme={"system"}`)

```math theme={"system"}
\text{base fee rate} =
\text{base factor}
\times
\text{bin step}
\times
10
\times
10^{\text{base fee power factor}}
```

## Block 9 (`math theme={"system"}`)

```math theme={"system"}
\text{variable fee rate}
=
\left\lceil
\frac{
\text{variable fee control}
\times
(\text{volatility accumulator} \times \text{bin step})^2
}{
100{,}000{,}000{,}000
}
\right\rceil
```

## Block 10 (`math theme={"system"}`)

```math theme={"system"}
\text{volatility accumulator}
=
\min(
\text{volatility reference} + |\text{index reference} - \text{active id}| \times 10{,}000,
\text{max volatility accumulator}
)
```

## Block 11 (`math theme={"system"}`)

```math theme={"system"}
\text{fee amount}
=
\left\lceil
\frac{\text{amount with fee} \times \text{total fee rate}}{1{,}000{,}000{,}000}
\right\rceil
```

## Block 12 (`math theme={"system"}`)

```math theme={"system"}
\text{amount excluding fee}
=
\text{amount with fee} - \text{fee amount}
```

## Block 13 (`math theme={"system"}`)

```math theme={"system"}
\text{fee amount}
=
\left\lceil
\frac{
\text{amount excluding fee} \times \text{total fee rate}
}{
1{,}000{,}000{,}000 - \text{total fee rate}
}
\right\rceil
```

## Block 14 (`math theme={"system"}`)

```math theme={"system"}
\text{amount including fee}
=
\text{amount excluding fee} + \text{fee amount}
```

## Block 15 (`math theme={"system"}`)

```math theme={"system"}
\text{protocol fee}
=
\left\lfloor
\frac{\text{trading fee} \times \text{protocol share}}{10{,}000}
\right\rfloor
```

## Block 16 (`math theme={"system"}`)

```math theme={"system"}
\text{LP fee}
=
\text{trading fee} - \text{protocol fee}
```

## Block 17 (`math theme={"system"}`)

```math theme={"system"}
\text{host fee}
=
\left\lfloor
\frac{\text{protocol fee} \times 2{,}000}{10{,}000}
\right\rfloor
```

## Block 18 (`math theme={"system"}`)

```math theme={"system"}
\text{protocol fee remainder}
=
\text{protocol fee} - \text{host fee}
```

## Block 19 (`math theme={"system"}`)

```math theme={"system"}
\text{trading fee}
=
\text{LP fee}
+
\text{protocol fee remainder}
+
\text{host fee}
```

## Block 20 (`math theme={"system"}`)

```math theme={"system"}
\text{total MM fee}
=
\left\lceil
\text{trading fee}
\times
\frac{\text{MM amount in}}{\text{total amount in}}
\right\rceil
```

## Block 21 (`math theme={"system"}`)

```math theme={"system"}
\text{total limit order fee}
=
\text{trading fee} - \text{total MM fee}
```

## Block 22 (`math theme={"system"}`)

```math theme={"system"}
\text{MM protocol fee}
=
\left\lfloor
\frac{\text{total MM fee} \times \text{protocol share}}{10{,}000}
\right\rfloor
```

## Block 23 (`math theme={"system"}`)

```math theme={"system"}
\text{MM LP fee}
=
\text{total MM fee} - \text{MM protocol fee}
```

## Block 24 (`math theme={"system"}`)

```math theme={"system"}
\text{limit order participant fee}
=
\left\lfloor
\frac{\text{total limit order fee} \times 5{,}000}{10{,}000}
\right\rfloor
```

## Block 25 (`math theme={"system"}`)

```math theme={"system"}
\text{limit order protocol fee}
=
\text{total limit order fee} - \text{limit order participant fee}
```

## Block 26 (`math theme={"system"}`)

```math theme={"system"}
\text{host fee on limit order}
=
\min
\left(
\left\lfloor
\frac{
\left\lfloor
\frac{\text{total limit order fee} \times \text{protocol share}}{10{,}000}
\right\rfloor
\times 2{,}000
}{
10{,}000
}
\right\rfloor,
\text{limit order protocol fee}
\right)
```

## Block 27 (`math theme={"system"}`)

```math theme={"system"}
\text{host fee}
=
\left\lfloor
\frac{\text{MM protocol fee} \times 2{,}000}{10{,}000}
\right\rfloor
+
\text{host fee on limit order}
```

## Block 28 (`math theme={"system"}`)

```math theme={"system"}
\text{protocol fee remainder}
=
\text{MM protocol fee}
+
\text{limit order protocol fee}
-
\text{host fee}
```

## Block 29 (`math theme={"system"}`)

```math theme={"system"}
\text{trading fee}
=
\text{MM LP fee}
+
\text{limit order participant fee}
+
\text{protocol fee remainder}
+
\text{host fee}
```

## Block 30 (`math theme={"system"}`)

```math theme={"system"}
L_\text{in} = P \cdot x_\text{in} + y_\text{in}
```

## Block 31 (`math theme={"system"}`)

```math theme={"system"}
\text{liquidity share} = L_\text{in}
```

## Block 32 (`math theme={"system"}`)

```math theme={"system"}
\text{liquidity share}
=
\left\lfloor
\frac{
L_\text{in} \times \text{existing liquidity supply}
}{
L_\text{bin}
}
\right\rfloor
```

## Block 33 (`math theme={"system"}`)

```math theme={"system"}
\text{amount out}_X
=
\left\lfloor
\frac{
\text{liquidity share removed} \times \text{bin amount}_X
}{
\text{bin liquidity supply}
}
\right\rfloor
```

## Block 34 (`math theme={"system"}`)

```math theme={"system"}
\text{amount out}_Y
=
\left\lfloor
\frac{
\text{liquidity share removed} \times \text{bin amount}_Y
}{
\text{bin liquidity supply}
}
\right\rfloor
```

## Block 35 (`math theme={"system"}`)

```math theme={"system"}
\text{composition fee}
=
\left\lfloor
\frac{
\Delta \text{amount}
\times
\text{total fee rate}
\times
(1{,}000{,}000{,}000 + \text{total fee rate})
}{
1{,}000{,}000{,}000^2
}
\right\rfloor
```

## Block 36 (`math theme={"system"}`)

```math theme={"system"}
\text{composition protocol fee}
=
\left\lfloor
\frac{\text{composition fee} \times \text{protocol share}}{10{,}000}
\right\rfloor
```

## Block 37 (`math theme={"system"}`)

```math theme={"system"}
\text{reward rate}
=
\frac{\text{new funded amount} + \text{remaining reward amount}}{\text{reward duration}}
```

## Block 38 (`math theme={"system"}`)

```math theme={"system"}
\Delta \text{reward per token}
=
\left\lfloor
\frac{
\text{seconds elapsed} \times \text{reward rate}
}{
\text{active bin liquidity supply}
}
\right\rfloor
```

## Block 39 (`math theme={"system"}`)

```math theme={"system"}
\text{minimum price}
=
P_\text{active}
\times
\frac{10{,}000 - \text{max price impact bps}}{10{,}000}
```

## Block 40 (`math theme={"system"}`)

```math theme={"system"}
\text{maximum effective price}
=
P_\text{active}
\times
\frac{10{,}000}{10{,}000 - \text{max price impact bps}}
```
