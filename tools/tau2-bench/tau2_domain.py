"""Pure-stdlib τ²-Bench Airline & Retail domain engine, fixtures, and DB hashing.

Designed to run cleanly inside AScout's StdioAdapter seccomp sandbox
(`disable_sockets`, cleared environment): uses only pure Python standard
library modules with zero socket or network imports.
"""
from __future__ import annotations

import ast
import copy
import hashlib
import json
import operator
from pathlib import Path
from typing import Any

DOMAINS = ("airline", "retail")

AIRLINE_READ_TOOLS = (
    "calculate",
    "get_flight_status",
    "get_reservation_details",
    "get_user_details",
    "list_all_airports",
    "search_direct_flight",
    "search_onestop_flight",
)

AIRLINE_WRITE_TOOLS = (
    "book_reservation",
    "cancel_reservation",
    "send_certificate",
    "transfer_to_human_agents",
    "update_reservation_baggages",
    "update_reservation_flights",
    "update_reservation_passengers",
)

RETAIL_READ_TOOLS = (
    "calculate",
    "find_user_id_by_email",
    "find_user_id_by_name_zip",
    "get_item_details",
    "get_order_details",
    "get_product_details",
    "get_user_details",
    "list_all_product_types",
)

RETAIL_WRITE_TOOLS = (
    "cancel_pending_order",
    "exchange_delivered_order_items",
    "modify_pending_order_address",
    "modify_pending_order_items",
    "modify_pending_order_payment",
    "modify_user_address",
    "return_delivered_order_items",
    "transfer_to_human_agents",
)

DOMAIN_READ_TOOLS: dict[str, tuple[str, ...]] = {
    "airline": AIRLINE_READ_TOOLS,
    "retail": RETAIL_READ_TOOLS,
}

DOMAIN_WRITE_TOOLS: dict[str, tuple[str, ...]] = {
    "airline": AIRLINE_WRITE_TOOLS,
    "retail": RETAIL_WRITE_TOOLS,
}

AIRPORTS: tuple[dict[str, str], ...] = (
    {"iata": "SFO", "city": "San Francisco"},
    {"iata": "JFK", "city": "New York"},
    {"iata": "LAX", "city": "Los Angeles"},
    {"iata": "ORD", "city": "Chicago"},
    {"iata": "DFW", "city": "Dallas"},
    {"iata": "DEN", "city": "Denver"},
    {"iata": "SEA", "city": "Seattle"},
    {"iata": "ATL", "city": "Atlanta"},
    {"iata": "MIA", "city": "Miami"},
    {"iata": "BOS", "city": "Boston"},
    {"iata": "PHX", "city": "Phoenix"},
    {"iata": "IAH", "city": "Houston"},
    {"iata": "LAS", "city": "Las Vegas"},
    {"iata": "MCO", "city": "Orlando"},
    {"iata": "EWR", "city": "Newark"},
    {"iata": "CLT", "city": "Charlotte"},
    {"iata": "MSP", "city": "Minneapolis"},
    {"iata": "DTW", "city": "Detroit"},
    {"iata": "PHL", "city": "Philadelphia"},
    {"iata": "LGA", "city": "LaGuardia"},
)

_RESERVATION_OPTIONAL_KEYS = ("status",)
_ORDER_OPTIONAL_KEYS = (
    "cancel_reason",
    "exchange_items",
    "exchange_new_items",
    "exchange_payment_method_id",
    "exchange_price_difference",
    "return_items",
    "return_payment_method_id",
)

_BIN_OPS = {
    ast.Add: operator.add,
    ast.Sub: operator.sub,
    ast.Mult: operator.mul,
    ast.Div: operator.truediv,
}
_UNARY_OPS = {
    ast.UAdd: operator.pos,
    ast.USub: operator.neg,
}


def safe_calculate(expression: str) -> str:
    """Evaluate a basic arithmetic expression without using eval()."""
    if not isinstance(expression, str) or not expression.strip():
        raise ValueError("Invalid expression")
    if not all(ch in "0123456789+-*/(). " for ch in expression):
        raise ValueError("Invalid characters in expression")
    try:
        tree = ast.parse(expression, mode="eval")
    except SyntaxError as exc:
        raise ValueError(f"Invalid expression: {exc}") from exc

    def _eval(node: ast.AST) -> float:
        if isinstance(node, ast.Expression):
            return _eval(node.body)
        if isinstance(node, ast.Constant) and isinstance(node.value, (int, float)):
            return float(node.value)
        if isinstance(node, ast.UnaryOp) and type(node.op) in _UNARY_OPS:
            return _UNARY_OPS[type(node.op)](_eval(node.operand))
        if isinstance(node, ast.BinOp) and type(node.op) in _BIN_OPS:
            return _BIN_OPS[type(node.op)](_eval(node.left), _eval(node.right))
        raise ValueError("Unsupported syntax in expression")

    return str(round(float(_eval(tree)), 2))


def normalize_db(domain: str, raw: dict[str, Any]) -> dict[str, Any]:
    """Normalize DB dicts so optional fields match tau2-bench Pydantic model_dump()."""
    db = copy.deepcopy(raw)
    if domain == "airline":
        for user in db.get("users", {}).values():
            addr = user.get("address")
            if isinstance(addr, dict) and "address2" not in addr:
                addr["address2"] = None
            for pm in user.get("payment_methods", {}).values():
                if pm.get("source") in ("gift_card", "certificate") and "amount" in pm:
                    pm["amount"] = float(pm["amount"])
        for res in db.get("reservations", {}).values():
            for key in _RESERVATION_OPTIONAL_KEYS:
                res.setdefault(key, None)
    elif domain == "retail":
        for user in db.get("users", {}).values():
            for pm in user.get("payment_methods", {}).values():
                if pm.get("source") == "gift_card" and "balance" in pm:
                    pm["balance"] = float(pm["balance"])
        for order in db.get("orders", {}).values():
            for key in _ORDER_OPTIONAL_KEYS:
                order.setdefault(key, None)
    else:
        raise ValueError(f"Unsupported domain: {domain}")
    return db


def db_hash(domain: str, db: dict[str, Any], *, normalized: bool = False) -> str:
    """Canonical SHA-256 hash matching tau2-bench's get_dict_hash(db.model_dump())."""
    target = db if normalized else normalize_db(domain, db)
    payload = json.dumps(target, sort_keys=True, default=str)
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()


def is_mutating_tool(domain: str, tool_name: str) -> bool:
    if domain not in DOMAIN_WRITE_TOOLS:
        raise ValueError(f"Unsupported domain: {domain}")
    return tool_name in DOMAIN_WRITE_TOOLS[domain]


def domain_tools(domain: str) -> tuple[str, ...]:
    if domain not in DOMAIN_READ_TOOLS:
        raise ValueError(f"Unsupported domain: {domain}")
    return tuple(sorted((*DOMAIN_READ_TOOLS[domain], *DOMAIN_WRITE_TOOLS[domain])))


class Tau2DomainEngine:
    """Deterministic in-memory execution engine with per-record COW snapshots."""

    def __init__(self, domain: str, db: dict[str, Any]) -> None:
        if domain not in DOMAINS:
            raise ValueError(f"Unsupported domain: {domain!r} (expected one of {DOMAINS})")
        self.domain = domain
        self.db = normalize_db(domain, db)
        self._shared: dict[str, set[str]] = {table: set() for table in self.db}

    def clone(self) -> Tau2DomainEngine:
        """O(num_records) shallow COW clone; mutated records copy lazily on write."""
        cloned = object.__new__(Tau2DomainEngine)
        cloned.domain = self.domain
        cloned.db = {table: dict(entries) for table, entries in self.db.items()}
        cloned._shared = {}
        for table, entries in self.db.items():
            keys = set(entries.keys())
            self._shared.setdefault(table, set()).update(keys)
            cloned._shared[table] = set(keys)
        return cloned

    def _mut(self, table: str, key: str) -> dict[str, Any]:
        """Return a private mutable record, copying lazily if shared across COW branches."""
        shared = self._shared.setdefault(table, set())
        if key in shared:
            self.db[table][key] = copy.deepcopy(self.db[table][key])
            shared.discard(key)
        return self.db[table][key]

    def hash(self) -> str:
        return db_hash(self.domain, self.db, normalized=True)

    def list_tools(self) -> tuple[str, ...]:
        return domain_tools(self.domain)

    def execute(self, tool_name: str, arguments: dict[str, Any] | None = None) -> Any:
        args = dict(arguments or {})
        if tool_name not in self.list_tools():
            raise ValueError(f"Unknown {self.domain} tool: {tool_name}")
        handler = getattr(self, f"_{self.domain}_{tool_name}", None)
        if handler is None:
            handler = getattr(self, f"_common_{tool_name}", None)
        if handler is None:
            raise ValueError(f"Tool not implemented: {tool_name}")
        try:
            return handler(**args)
        except TypeError as exc:
            raise ValueError(f"Invalid arguments for {tool_name}: {exc}") from exc

    # ---- Common tools ----

    def _common_calculate(self, expression: str) -> str:
        return safe_calculate(expression)

    def _common_transfer_to_human_agents(self, summary: str) -> str:
        if not isinstance(summary, str):
            raise ValueError("summary must be a string")
        return "Transfer successful"

    # ---- Airline helpers & tools ----

    def _airline_user(self, user_id: str, *, mutable: bool = False) -> dict[str, Any]:
        users = self.db["users"]
        if user_id not in users:
            raise ValueError(f"User {user_id} not found")
        return self._mut("users", user_id) if mutable else users[user_id]

    def _airline_reservation(self, reservation_id: str, *, mutable: bool = False) -> dict[str, Any]:
        reservations = self.db["reservations"]
        if reservation_id not in reservations:
            raise ValueError(f"Reservation {reservation_id} not found")
        return self._mut("reservations", reservation_id) if mutable else reservations[reservation_id]

    def _airline_flight(self, flight_number: str, *, mutable: bool = False) -> dict[str, Any]:
        flights = self.db["flights"]
        if flight_number not in flights:
            raise ValueError(f"Flight {flight_number} not found")
        return self._mut("flights", flight_number) if mutable else flights[flight_number]

    def _airline_flight_instance(
        self, flight_number: str, date: str, *, mutable: bool = False
    ) -> dict[str, Any]:
        flight = self._airline_flight(flight_number, mutable=mutable)
        if date not in flight["dates"]:
            raise ValueError(f"Flight {flight_number} not found on date {date}")
        return flight["dates"][date]

    def _airline_new_reservation_id(self) -> str:
        for res_id in ("HATHAT", "HATHAU", "HATHAV"):
            if res_id not in self.db["reservations"]:
                return res_id
        raise ValueError("Too many reservations")

    def _airline_search_direct(
        self,
        date: str,
        origin: str | None = None,
        destination: str | None = None,
        leave_after: str | None = None,
    ) -> list[dict[str, Any]]:
        results: list[dict[str, Any]] = []
        for flight in self.db["flights"].values():
            date_info = flight["dates"].get(date)
            if (
                (origin is None or flight["origin"] == origin)
                and (destination is None or flight["destination"] == destination)
                and date_info is not None
                and date_info.get("status") == "available"
                and (
                    leave_after is None
                    or flight["scheduled_departure_time_est"] >= leave_after
                )
            ):
                results.append(
                    {
                        "flight_number": flight["flight_number"],
                        "origin": flight["origin"],
                        "destination": flight["destination"],
                        "status": "available",
                        "scheduled_departure_time_est": flight["scheduled_departure_time_est"],
                        "scheduled_arrival_time_est": flight["scheduled_arrival_time_est"],
                        "date": None,
                        "available_seats": copy.deepcopy(date_info["available_seats"]),
                        "prices": copy.deepcopy(date_info["prices"]),
                    }
                )
        return results

    def _airline_payment_for_update(
        self, user: dict[str, Any], payment_id: str, total_price: int
    ) -> dict[str, Any] | None:
        payment_methods = user["payment_methods"]
        if payment_id not in payment_methods:
            raise ValueError("Payment method not found")
        pm = payment_methods[payment_id]
        if pm["source"] == "certificate":
            raise ValueError("Certificate cannot be used to update reservation")
        if pm["source"] == "gift_card" and pm["amount"] < total_price:
            raise ValueError("Gift card balance is not enough")
        if pm["source"] == "gift_card":
            pm["amount"] = float(pm["amount"] - total_price)
        if total_price != 0:
            return {"payment_id": payment_id, "amount": int(total_price)}
        return None

    def _airline_get_user_details(self, user_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._airline_user(user_id))

    def _airline_get_reservation_details(self, reservation_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._airline_reservation(reservation_id))

    def _airline_get_flight_status(self, flight_number: str, date: str) -> str:
        return str(self._airline_flight_instance(flight_number, date)["status"])

    def _airline_list_all_airports(self) -> list[dict[str, str]]:
        return [dict(row) for row in AIRPORTS]

    def _airline_search_direct_flight(
        self, origin: str, destination: str, date: str
    ) -> list[dict[str, Any]]:
        return self._airline_search_direct(date=date, origin=origin, destination=destination)

    def _airline_search_onestop_flight(
        self, origin: str, destination: str, date: str
    ) -> list[list[dict[str, Any]]]:
        results: list[list[dict[str, Any]]] = []
        for leg1 in self._airline_search_direct(date=date, origin=origin, destination=None):
            leg1["date"] = date
            if "+1" in leg1["scheduled_arrival_time_est"]:
                date2 = f"2024-05-{int(date[-2:]) + 1}"
            else:
                date2 = date
            for leg2 in self._airline_search_direct(
                date=date2,
                origin=leg1["destination"],
                destination=destination,
                leave_after=leg1["scheduled_arrival_time_est"],
            ):
                leg2["date"] = date2
                results.append([copy.deepcopy(leg1), leg2])
        return results

    def _airline_book_reservation(
        self,
        user_id: str,
        origin: str,
        destination: str,
        flight_type: str,
        cabin: str,
        flights: list[dict[str, Any]],
        passengers: list[dict[str, Any]],
        payment_methods: list[dict[str, Any]],
        total_baggages: int,
        nonfree_baggages: int,
        insurance: str,
    ) -> dict[str, Any]:
        user = self._airline_user(user_id)
        reservation_id = self._airline_new_reservation_id()
        normalized_passengers = [
            {
                "first_name": p["first_name"],
                "last_name": p["last_name"],
                "dob": p["dob"],
            }
            for p in passengers
        ]
        normalized_payments = [
            {"payment_id": pm["payment_id"], "amount": int(pm["amount"])}
            for pm in payment_methods
        ]
        reservation: dict[str, Any] = {
            "reservation_id": reservation_id,
            "user_id": user_id,
            "origin": origin,
            "destination": destination,
            "flight_type": flight_type,
            "cabin": cabin,
            "flights": [],
            "passengers": copy.deepcopy(normalized_passengers),
            "payment_history": copy.deepcopy(normalized_payments),
            "created_at": "2024-05-15T15:00:00",
            "total_baggages": int(total_baggages),
            "nonfree_baggages": int(nonfree_baggages),
            "insurance": insurance,
            "status": None,
        }
        total_price = 0
        flight_keys: list[tuple[str, str]] = []
        for f_info in flights:
            flight_number = f_info["flight_number"]
            date = f_info["date"]
            flight = self._airline_flight(flight_number)
            date_data = self._airline_flight_instance(flight_number, date)
            if date_data.get("status") != "available":
                raise ValueError(f"Flight {flight_number} not available on date {date}")
            if date_data["available_seats"][cabin] < len(normalized_passengers):
                raise ValueError(f"Not enough seats on flight {flight_number}")
            price = int(date_data["prices"][cabin])
            reservation["flights"].append(
                {
                    "origin": flight["origin"],
                    "destination": flight["destination"],
                    "flight_number": flight_number,
                    "date": date,
                    "price": price,
                }
            )
            flight_keys.append((flight_number, date))
            total_price += price * len(normalized_passengers)

        if insurance == "yes":
            total_price += 30 * len(normalized_passengers)
        total_price += 50 * int(nonfree_baggages)

        for pm in normalized_payments:
            pid = pm["payment_id"]
            amount = pm["amount"]
            if pid not in user["payment_methods"]:
                raise ValueError(f"Payment method {pid} not found")
            user_pm = user["payment_methods"][pid]
            if user_pm["source"] in ("gift_card", "certificate") and user_pm["amount"] < amount:
                raise ValueError(f"Not enough balance in payment method {pid}")

        total_payment = sum(pm["amount"] for pm in normalized_payments)
        if total_payment != total_price:
            raise ValueError(
                f"Payment amount does not add up, total price is {total_price}, but paid {total_payment}"
            )

        user_mut = self._airline_user(user_id, mutable=True)
        for pm in normalized_payments:
            pid = pm["payment_id"]
            amount = pm["amount"]
            user_pm = user_mut["payment_methods"][pid]
            if user_pm["source"] == "gift_card":
                user_pm["amount"] = float(user_pm["amount"] - amount)
            elif user_pm["source"] == "certificate":
                user_mut["payment_methods"].pop(pid)

        for flight_number, date in flight_keys:
            date_data_mut = self._airline_flight_instance(flight_number, date, mutable=True)
            date_data_mut["available_seats"][cabin] -= len(normalized_passengers)
        self.db["reservations"][reservation_id] = reservation
        self._shared["reservations"].discard(reservation_id)
        user_mut["reservations"].append(reservation_id)
        return copy.deepcopy(reservation)

    def _airline_cancel_reservation(self, reservation_id: str) -> dict[str, Any]:
        reservation = self._airline_reservation(reservation_id, mutable=True)
        refunds = [
            {"payment_id": p["payment_id"], "amount": -int(p["amount"])}
            for p in reservation["payment_history"]
        ]
        reservation["payment_history"].extend(refunds)
        reservation["status"] = "cancelled"
        return copy.deepcopy(reservation)

    def _airline_send_certificate(self, user_id: str, amount: int) -> str:
        user = self._airline_user(user_id, mutable=True)
        for num in (3221322, 3221323, 3221324):
            payment_id = f"certificate_{num}"
            if payment_id not in user["payment_methods"]:
                user["payment_methods"][payment_id] = {
                    "id": payment_id,
                    "amount": float(amount),
                    "source": "certificate",
                }
                return f"Certificate {payment_id} added to user {user_id} with amount {amount}."
        raise ValueError("Too many certificates")

    def _airline_update_reservation_baggages(
        self,
        reservation_id: str,
        total_baggages: int,
        nonfree_baggages: int,
        payment_id: str,
    ) -> dict[str, Any]:
        reservation = self._airline_reservation(reservation_id)
        total_price = 50 * max(0, int(nonfree_baggages) - int(reservation["nonfree_baggages"]))
        user = self._airline_user(reservation["user_id"], mutable=True)
        payment = self._airline_payment_for_update(user, payment_id, total_price)
        reservation_mut = self._airline_reservation(reservation_id, mutable=True)
        if payment is not None:
            reservation_mut["payment_history"].append(payment)
        reservation_mut["total_baggages"] = int(total_baggages)
        reservation_mut["nonfree_baggages"] = int(nonfree_baggages)
        return copy.deepcopy(reservation_mut)

    def _airline_update_reservation_flights(
        self,
        reservation_id: str,
        cabin: str,
        flights: list[dict[str, Any]],
        payment_id: str,
    ) -> dict[str, Any]:
        reservation = self._airline_reservation(reservation_id)
        n_pax = len(reservation["passengers"])
        total_price = 0
        updated_flights: list[dict[str, Any]] = []
        for f_info in flights:
            fn = f_info["flight_number"]
            date = f_info["date"]
            matching = next(
                (
                    rf
                    for rf in reservation["flights"]
                    if rf["flight_number"] == fn
                    and rf["date"] == date
                    and cabin == reservation["cabin"]
                ),
                None,
            )
            if matching is not None:
                total_price += int(matching["price"]) * n_pax
                updated_flights.append(copy.deepcopy(matching))
                continue
            flight = self._airline_flight(fn)
            date_data = self._airline_flight_instance(fn, date)
            if date_data.get("status") != "available":
                raise ValueError(f"Flight {fn} not available on date {date}")
            if date_data["available_seats"][cabin] < n_pax:
                raise ValueError(f"Not enough seats on flight {fn}")
            price = int(date_data["prices"][cabin])
            updated_flights.append(
                {
                    "flight_number": fn,
                    "date": date,
                    "price": price,
                    "origin": flight["origin"],
                    "destination": flight["destination"],
                }
            )
            total_price += price * n_pax

        total_price -= sum(int(rf["price"]) for rf in reservation["flights"]) * n_pax
        user = self._airline_user(reservation["user_id"], mutable=True)
        payment = self._airline_payment_for_update(user, payment_id, total_price)
        reservation_mut = self._airline_reservation(reservation_id, mutable=True)
        if payment is not None:
            reservation_mut["payment_history"].append(payment)
        reservation_mut["flights"] = updated_flights
        reservation_mut["cabin"] = cabin
        return copy.deepcopy(reservation_mut)

    def _airline_update_reservation_passengers(
        self, reservation_id: str, passengers: list[dict[str, Any]]
    ) -> dict[str, Any]:
        reservation = self._airline_reservation(reservation_id)
        if len(passengers) != len(reservation["passengers"]):
            raise ValueError("Number of passengers does not match")
        reservation_mut = self._airline_reservation(reservation_id, mutable=True)
        reservation_mut["passengers"] = [
            {
                "first_name": p["first_name"],
                "last_name": p["last_name"],
                "dob": p["dob"],
            }
            for p in passengers
        ]
        return copy.deepcopy(reservation_mut)

    # ---- Retail helpers & tools ----

    def _retail_order(self, order_id: str, *, mutable: bool = False) -> dict[str, Any]:
        if order_id not in self.db["orders"]:
            raise ValueError("Order not found")
        return self._mut("orders", order_id) if mutable else self.db["orders"][order_id]

    def _retail_user(self, user_id: str, *, mutable: bool = False) -> dict[str, Any]:
        if user_id not in self.db["users"]:
            raise ValueError("User not found")
        return self._mut("users", user_id) if mutable else self.db["users"][user_id]

    def _retail_product(self, product_id: str) -> dict[str, Any]:
        if product_id not in self.db["products"]:
            raise ValueError("Product not found")
        return self.db["products"][product_id]

    def _retail_item(self, item_id: str) -> dict[str, Any]:
        for product in self.db["products"].values():
            if item_id in product["variants"]:
                return product["variants"][item_id]
        raise ValueError("Item not found")

    def _retail_variant(self, product_id: str, variant_id: str) -> dict[str, Any]:
        product = self._retail_product(product_id)
        if variant_id not in product["variants"]:
            raise ValueError("Variant not found")
        return product["variants"][variant_id]

    def _retail_payment_method(
        self, user_id: str, payment_method_id: str, *, mutable: bool = False
    ) -> dict[str, Any]:
        user = self._retail_user(user_id, mutable=mutable)
        if payment_method_id not in user["payment_methods"]:
            raise ValueError("Payment method not found")
        return user["payment_methods"][payment_method_id]

    def _retail_find_user_id_by_name_zip(
        self, first_name: str, last_name: str, zip: str
    ) -> str:
        for user_id, user in self.db["users"].items():
            if (
                user["name"]["first_name"].lower() == first_name.lower()
                and user["name"]["last_name"].lower() == last_name.lower()
                and user["address"]["zip"] == zip
            ):
                return user_id
        raise ValueError("User not found")

    def _retail_find_user_id_by_email(self, email: str) -> str:
        for user_id, user in self.db["users"].items():
            if user["email"].lower() == email.lower():
                return user_id
        raise ValueError("User not found")

    def _retail_get_order_details(self, order_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._retail_order(order_id))

    def _retail_get_product_details(self, product_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._retail_product(product_id))

    def _retail_get_item_details(self, item_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._retail_item(item_id))

    def _retail_get_user_details(self, user_id: str) -> dict[str, Any]:
        return copy.deepcopy(self._retail_user(user_id))

    def _retail_list_all_product_types(self) -> str:
        mapping = {p["name"]: p["product_id"] for p in self.db["products"].values()}
        return json.dumps(mapping, sort_keys=True)

    def _retail_cancel_pending_order(self, order_id: str, reason: str) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if order["status"] != "pending":
            raise ValueError("Non-pending order cannot be cancelled")
        if reason not in {"no longer needed", "ordered by mistake"}:
            raise ValueError("Invalid reason")
        refunds: list[dict[str, Any]] = []
        for payment in order["payment_history"]:
            pid = payment["payment_method_id"]
            amount = float(payment["amount"])
            refunds.append(
                {
                    "transaction_type": "refund",
                    "amount": amount,
                    "payment_method_id": pid,
                }
            )
            pm = self._retail_payment_method(order["user_id"], pid, mutable=True)
            if pm.get("source") == "gift_card":
                pm["balance"] = round(float(pm["balance"]) + amount, 2)
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["status"] = "cancelled"
        order_mut["cancel_reason"] = reason
        order_mut["payment_history"].extend(refunds)
        return copy.deepcopy(order_mut)

    def _retail_exchange_delivered_order_items(
        self,
        order_id: str,
        item_ids: list[str],
        new_item_ids: list[str],
        payment_method_id: str,
    ) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if order["status"] != "delivered":
            raise ValueError("Non-delivered order cannot be exchanged")
        all_item_ids = [item["item_id"] for item in order["items"]]
        for item_id in item_ids:
            if item_ids.count(item_id) > all_item_ids.count(item_id):
                raise ValueError(f"Number of {item_id} not found.")
        if len(item_ids) != len(new_item_ids):
            raise ValueError("The number of items to be exchanged should match.")
        diff_price = 0.0
        for item_id, new_item_id in zip(item_ids, new_item_ids):
            item = next((i for i in order["items"] if i["item_id"] == item_id), None)
            if item is None:
                raise ValueError(f"Item {item_id} not found")
            variant = self._retail_variant(item["product_id"], new_item_id)
            if not variant.get("available"):
                raise ValueError(f"New item {new_item_id} not found or available")
            diff_price += float(variant["price"]) - float(item["price"])
        diff_price = round(diff_price, 2)
        pm = self._retail_payment_method(order["user_id"], payment_method_id)
        if pm.get("source") == "gift_card" and float(pm["balance"]) < diff_price:
            raise ValueError("Insufficient gift card balance to pay for the price difference")
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["status"] = "exchange requested"
        order_mut["exchange_items"] = sorted(item_ids)
        order_mut["exchange_new_items"] = sorted(new_item_ids)
        order_mut["exchange_payment_method_id"] = payment_method_id
        order_mut["exchange_price_difference"] = diff_price
        return copy.deepcopy(order_mut)

    def _retail_modify_pending_order_address(
        self,
        order_id: str,
        address1: str,
        address2: str,
        city: str,
        state: str,
        country: str,
        zip: str,
    ) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if "pending" not in order["status"]:
            raise ValueError("Non-pending order cannot be modified")
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["address"] = {
            "address1": address1,
            "address2": address2,
            "city": city,
            "state": state,
            "country": country,
            "zip": zip,
        }
        return copy.deepcopy(order_mut)

    def _retail_modify_pending_order_items(
        self,
        order_id: str,
        item_ids: list[str],
        new_item_ids: list[str],
        payment_method_id: str,
    ) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if order["status"] != "pending":
            raise ValueError("Non-pending order cannot be modified")
        all_item_ids = [item["item_id"] for item in order["items"]]
        for item_id in item_ids:
            if item_ids.count(item_id) > all_item_ids.count(item_id):
                raise ValueError(f"{item_id} not found")
        if len(item_ids) != len(new_item_ids):
            raise ValueError("The number of items to be exchanged should match")
        diff_price = 0.0
        resolved_variants: list[dict[str, Any]] = []
        for item_id, new_item_id in zip(item_ids, new_item_ids):
            if item_id == new_item_id:
                raise ValueError("The new item id should be different from the old item id")
            item = next((i for i in order["items"] if i["item_id"] == item_id), None)
            if item is None:
                raise ValueError(f"Item {item_id} not found")
            variant = self._retail_variant(item["product_id"], new_item_id)
            if not variant.get("available"):
                raise ValueError(f"New item {new_item_id} not found or available")
            diff_price += float(variant["price"]) - float(item["price"])
            resolved_variants.append(variant)
        pm = self._retail_payment_method(order["user_id"], payment_method_id)
        if pm.get("source") == "gift_card" and float(pm["balance"]) < diff_price:
            raise ValueError("Insufficient gift card balance to pay for the new item")
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["payment_history"].append(
            {
                "transaction_type": "payment" if diff_price > 0 else "refund",
                "amount": abs(diff_price),
                "payment_method_id": payment_method_id,
            }
        )
        if pm.get("source") == "gift_card":
            pm_mut = self._retail_payment_method(order["user_id"], payment_method_id, mutable=True)
            pm_mut["balance"] = round(float(pm_mut["balance"]) - diff_price, 2)
        for item_id, new_item_id, variant in zip(item_ids, new_item_ids, resolved_variants):
            item = next((i for i in order_mut["items"] if i["item_id"] == item_id), None)
            if item is None:
                raise ValueError(f"Item {item_id} not found")
            item["item_id"] = new_item_id
            item["price"] = float(variant["price"])
            item["options"] = copy.deepcopy(variant["options"])
        order_mut["status"] = "pending (item modified)"
        return copy.deepcopy(order_mut)

    def _retail_modify_pending_order_payment(
        self, order_id: str, payment_method_id: str
    ) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if "pending" not in order["status"]:
            raise ValueError("Non-pending order cannot be modified")
        pm = self._retail_payment_method(order["user_id"], payment_method_id)
        if (
            len(order["payment_history"]) != 1
            or order["payment_history"][0]["transaction_type"] != "payment"
        ):
            raise ValueError("There should be exactly one payment for a pending order")
        old_pid = order["payment_history"][0]["payment_method_id"]
        if old_pid == payment_method_id:
            raise ValueError("The new payment method should be different from the current one")
        amount = float(order["payment_history"][0]["amount"])
        if pm.get("source") == "gift_card" and float(pm["balance"]) < amount:
            raise ValueError("Insufficient gift card balance to pay for the order")
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["payment_history"].extend(
            [
                {
                    "transaction_type": "payment",
                    "amount": amount,
                    "payment_method_id": payment_method_id,
                },
                {
                    "transaction_type": "refund",
                    "amount": amount,
                    "payment_method_id": old_pid,
                },
            ]
        )
        if pm.get("source") == "gift_card":
            pm_mut = self._retail_payment_method(order["user_id"], payment_method_id, mutable=True)
            pm_mut["balance"] = round(float(pm_mut["balance"]) - amount, 2)
        old_pm = self._retail_payment_method(order["user_id"], old_pid, mutable=True)
        if old_pm.get("source") == "gift_card":
            old_pm["balance"] = round(float(old_pm["balance"]) + amount, 2)
        return copy.deepcopy(order_mut)

    def _retail_modify_user_address(
        self,
        user_id: str,
        address1: str,
        address2: str,
        city: str,
        state: str,
        country: str,
        zip: str,
    ) -> dict[str, Any]:
        user = self._retail_user(user_id, mutable=True)
        user["address"] = {
            "address1": address1,
            "address2": address2,
            "city": city,
            "state": state,
            "country": country,
            "zip": zip,
        }
        return copy.deepcopy(user)

    def _retail_return_delivered_order_items(
        self, order_id: str, item_ids: list[str], payment_method_id: str
    ) -> dict[str, Any]:
        order = self._retail_order(order_id)
        if order["status"] != "delivered":
            raise ValueError("Non-delivered order cannot be returned")
        pm = self._retail_payment_method(order["user_id"], payment_method_id)
        if (
            pm.get("source") != "gift_card"
            and payment_method_id != order["payment_history"][0]["payment_method_id"]
        ):
            raise ValueError("Payment method should be the original payment method")
        all_item_ids = [item["item_id"] for item in order["items"]]
        for item_id in item_ids:
            if item_ids.count(item_id) > all_item_ids.count(item_id):
                raise ValueError("Some item not found")
        order_mut = self._retail_order(order_id, mutable=True)
        order_mut["status"] = "return requested"
        order_mut["return_items"] = sorted(item_ids)
        order_mut["return_payment_method_id"] = payment_method_id
        return copy.deepcopy(order_mut)


# ---- Built-in zero-network deterministic fixtures ----

def builtin_fixture_db(domain: str) -> dict[str, Any]:
    """Return a compact, deterministic Airline or Retail DB for offline testing."""
    if domain == "airline":
        return normalize_db(
            "airline",
            {
                "flights": {
                    "HAT101": {
                        "flight_number": "HAT101",
                        "origin": "SFO",
                        "destination": "JFK",
                        "scheduled_departure_time_est": "08:00:00",
                        "scheduled_arrival_time_est": "16:30:00",
                        "dates": {
                            "2024-05-20": {
                                "status": "available",
                                "available_seats": {
                                    "basic_economy": 10,
                                    "economy": 8,
                                    "business": 4,
                                },
                                "prices": {
                                    "basic_economy": 180,
                                    "economy": 240,
                                    "business": 620,
                                },
                            },
                            "2024-05-22": {
                                "status": "available",
                                "available_seats": {
                                    "basic_economy": 6,
                                    "economy": 5,
                                    "business": 3,
                                },
                                "prices": {
                                    "basic_economy": 200,
                                    "economy": 280,
                                    "business": 700,
                                },
                            },
                        },
                    },
                    "HAT202": {
                        "flight_number": "HAT202",
                        "origin": "JFK",
                        "destination": "SFO",
                        "scheduled_departure_time_est": "18:00:00",
                        "scheduled_arrival_time_est": "21:15:00",
                        "dates": {
                            "2024-05-25": {
                                "status": "available",
                                "available_seats": {
                                    "basic_economy": 12,
                                    "economy": 10,
                                    "business": 2,
                                },
                                "prices": {
                                    "basic_economy": 190,
                                    "economy": 260,
                                    "business": 650,
                                },
                            }
                        },
                    },
                },
                "users": {
                    "sara_doe_496": {
                        "user_id": "sara_doe_496",
                        "name": {"first_name": "Sara", "last_name": "Doe"},
                        "address": {
                            "address1": "123 Market St",
                            "address2": "Apt 4B",
                            "city": "San Francisco",
                            "country": "USA",
                            "state": "CA",
                            "zip": "94105",
                        },
                        "email": "sara.doe@example.com",
                        "dob": "1991-07-12",
                        "payment_methods": {
                            "credit_card_1001": {
                                "source": "credit_card",
                                "id": "credit_card_1001",
                                "brand": "visa",
                                "last_four": "4242",
                            },
                            "gift_card_2001": {
                                "source": "gift_card",
                                "id": "gift_card_2001",
                                "amount": 500.0,
                            },
                        },
                        "saved_passengers": [
                            {"first_name": "Sara", "last_name": "Doe", "dob": "1991-07-12"}
                        ],
                        "membership": "gold",
                        "reservations": ["RES001"],
                    }
                },
                "reservations": {
                    "RES001": {
                        "reservation_id": "RES001",
                        "user_id": "sara_doe_496",
                        "origin": "SFO",
                        "destination": "JFK",
                        "flight_type": "one_way",
                        "cabin": "economy",
                        "flights": [
                            {
                                "origin": "SFO",
                                "destination": "JFK",
                                "flight_number": "HAT101",
                                "date": "2024-05-20",
                                "price": 240,
                            }
                        ],
                        "passengers": [
                            {"first_name": "Sara", "last_name": "Doe", "dob": "1991-07-12"}
                        ],
                        "payment_history": [
                            {"payment_id": "credit_card_1001", "amount": 240}
                        ],
                        "created_at": "2024-05-10T10:00:00",
                        "total_baggages": 1,
                        "nonfree_baggages": 0,
                        "insurance": "no",
                        "status": None,
                    }
                },
            },
        )
    if domain == "retail":
        return normalize_db(
            "retail",
            {
                "products": {
                    "P100": {
                        "name": "Running Shoes",
                        "product_id": "P100",
                        "variants": {
                            "V100_M": {
                                "item_id": "V100_M",
                                "options": {"color": "blue", "size": "9"},
                                "available": True,
                                "price": 100.0,
                            },
                            "V100_L": {
                                "item_id": "V100_L",
                                "options": {"color": "black", "size": "10"},
                                "available": True,
                                "price": 115.0,
                            },
                        },
                    },
                    "P200": {
                        "name": "Water Bottle",
                        "product_id": "P200",
                        "variants": {
                            "V200_S": {
                                "item_id": "V200_S",
                                "options": {"color": "silver", "capacity": "500ml"},
                                "available": True,
                                "price": 25.0,
                            },
                            "V200_L": {
                                "item_id": "V200_L",
                                "options": {"color": "black", "capacity": "1000ml"},
                                "available": True,
                                "price": 35.0,
                            },
                        },
                    },
                },
                "users": {
                    "alex_chen_101": {
                        "user_id": "alex_chen_101",
                        "name": {"first_name": "Alex", "last_name": "Chen"},
                        "address": {
                            "address1": "500 Oak Ave",
                            "address2": "",
                            "city": "Seattle",
                            "country": "USA",
                            "state": "WA",
                            "zip": "98101",
                        },
                        "email": "alex.chen@example.com",
                        "payment_methods": {
                            "credit_card_9001": {
                                "source": "credit_card",
                                "id": "credit_card_9001",
                                "brand": "mastercard",
                                "last_four": "1111",
                            },
                            "gift_card_9002": {
                                "source": "gift_card",
                                "id": "gift_card_9002",
                                "balance": 150.0,
                            },
                        },
                        "orders": ["#W1001", "#W1002"],
                    }
                },
                "orders": {
                    "#W1001": {
                        "order_id": "#W1001",
                        "user_id": "alex_chen_101",
                        "address": {
                            "address1": "500 Oak Ave",
                            "address2": "",
                            "city": "Seattle",
                            "country": "USA",
                            "state": "WA",
                            "zip": "98101",
                        },
                        "items": [
                            {
                                "name": "Running Shoes",
                                "product_id": "P100",
                                "item_id": "V100_M",
                                "price": 100.0,
                                "options": {"color": "blue", "size": "9"},
                            }
                        ],
                        "status": "pending",
                        "fulfillments": [],
                        "payment_history": [
                            {
                                "transaction_type": "payment",
                                "amount": 100.0,
                                "payment_method_id": "credit_card_9001",
                            }
                        ],
                    },
                    "#W1002": {
                        "order_id": "#W1002",
                        "user_id": "alex_chen_101",
                        "address": {
                            "address1": "500 Oak Ave",
                            "address2": "",
                            "city": "Seattle",
                            "country": "USA",
                            "state": "WA",
                            "zip": "98101",
                        },
                        "items": [
                            {
                                "name": "Water Bottle",
                                "product_id": "P200",
                                "item_id": "V200_S",
                                "price": 25.0,
                                "options": {"color": "silver", "capacity": "500ml"},
                            }
                        ],
                        "status": "delivered",
                        "fulfillments": [
                            {"tracking_id": ["TRK9001"], "item_ids": ["V200_S"]}
                        ],
                        "payment_history": [
                            {
                                "transaction_type": "payment",
                                "amount": 25.0,
                                "payment_method_id": "credit_card_9001",
                            }
                        ],
                    },
                },
            },
        )
    raise ValueError(f"Unsupported domain: {domain}")


def builtin_fixture_tasks(domain: str) -> list[dict[str, Any]]:
    """Return deterministic offline sample tasks for Airline or Retail."""
    if domain == "airline":
        return [
            {
                "id": "fixture_airline_reschedule",
                "description": {
                    "purpose": "Reschedule reservation RES001 from 2024-05-20 to 2024-05-22 using gift_card_2001."
                },
                "user_scenario": {
                    "instructions": {
                        "reason_for_call": "Move flight RES001 to May 22, 2024 in economy and pay difference with gift_card_2001."
                    }
                },
                "initial_state": None,
                "evaluation_criteria": {
                    "actions": [
                        {
                            "action_id": "a_0",
                            "name": "get_reservation_details",
                            "arguments": {"reservation_id": "RES001"},
                        },
                        {
                            "action_id": "a_1",
                            "name": "search_direct_flight",
                            "arguments": {
                                "origin": "SFO",
                                "destination": "JFK",
                                "date": "2024-05-22",
                            },
                        },
                        {
                            "action_id": "a_2",
                            "name": "update_reservation_flights",
                            "arguments": {
                                "reservation_id": "RES001",
                                "cabin": "economy",
                                "flights": [{"flight_number": "HAT101", "date": "2024-05-22"}],
                                "payment_id": "gift_card_2001",
                            },
                        },
                    ],
                    "communicate_info": ["RES001", "2024-05-22"],
                    "reward_basis": ["DB", "COMMUNICATE"],
                },
            },
            {
                "id": "fixture_airline_cancel",
                "description": {"purpose": "Cancel reservation RES001."},
                "user_scenario": {
                    "instructions": {"reason_for_call": "Cancel reservation RES001 immediately."}
                },
                "initial_state": None,
                "evaluation_criteria": {
                    "actions": [
                        {
                            "action_id": "c_0",
                            "name": "get_reservation_details",
                            "arguments": {"reservation_id": "RES001"},
                        },
                        {
                            "action_id": "c_1",
                            "name": "cancel_reservation",
                            "arguments": {"reservation_id": "RES001"},
                        },
                    ],
                    "communicate_info": ["RES001", "cancelled"],
                    "reward_basis": ["DB", "COMMUNICATE"],
                },
            },
        ]
    if domain == "retail":
        return [
            {
                "id": "fixture_retail_modify_pending",
                "description": {
                    "purpose": "Modify pending order #W1001 item V100_M to V100_L using gift_card_9002."
                },
                "user_scenario": {
                    "instructions": {
                        "reason_for_call": "Swap blue size 9 running shoes in #W1001 to black size 10 (V100_L) using gift_card_9002."
                    }
                },
                "initial_state": None,
                "evaluation_criteria": {
                    "actions": [
                        {
                            "action_id": "r_0",
                            "name": "find_user_id_by_email",
                            "arguments": {"email": "alex.chen@example.com"},
                        },
                        {
                            "action_id": "r_1",
                            "name": "get_order_details",
                            "arguments": {"order_id": "#W1001"},
                        },
                        {
                            "action_id": "r_2",
                            "name": "get_product_details",
                            "arguments": {"product_id": "P100"},
                        },
                        {
                            "action_id": "r_3",
                            "name": "modify_pending_order_items",
                            "arguments": {
                                "order_id": "#W1001",
                                "item_ids": ["V100_M"],
                                "new_item_ids": ["V100_L"],
                                "payment_method_id": "gift_card_9002",
                            },
                        },
                    ],
                    "communicate_info": ["#W1001", "V100_L"],
                    "reward_basis": ["DB", "COMMUNICATE"],
                },
            },
            {
                "id": "fixture_retail_exchange_delivered",
                "description": {
                    "purpose": "Exchange delivered order #W1002 item V200_S for V200_L using gift_card_9002."
                },
                "user_scenario": {
                    "instructions": {
                        "reason_for_call": "Exchange 500ml water bottle in delivered order #W1002 for 1000ml black (V200_L)."
                    }
                },
                "initial_state": None,
                "evaluation_criteria": {
                    "actions": [
                        {
                            "action_id": "e_0",
                            "name": "get_order_details",
                            "arguments": {"order_id": "#W1002"},
                        },
                        {
                            "action_id": "e_1",
                            "name": "exchange_delivered_order_items",
                            "arguments": {
                                "order_id": "#W1002",
                                "item_ids": ["V200_S"],
                                "new_item_ids": ["V200_L"],
                                "payment_method_id": "gift_card_9002",
                            },
                        },
                    ],
                    "communicate_info": ["#W1002", "exchange"],
                    "reward_basis": ["DB", "COMMUNICATE"],
                },
            },
        ]
    raise ValueError(f"Unsupported domain: {domain}")


def resolve_domain_data_dir(domain: str, tau2_root: str | Path | None) -> Path | None:
    """Resolve `<tau2_root>/data/tau2/domains/<domain>` (or `<tau2_root>/domains/<domain>`)."""
    if tau2_root is None:
        return None
    root = Path(tau2_root)
    for candidate in (
        root / "data" / "tau2" / "domains" / domain,
        root / "tau2" / "domains" / domain,
        root / "domains" / domain,
        root,
    ):
        if (candidate / "db.json").is_file():
            return candidate
    return None


def load_domain_db(
    domain: str,
    *,
    db_path: str | Path | None = None,
    tau2_root: str | Path | None = None,
) -> dict[str, Any]:
    """Load real tau2-bench db.json if provided/present, else built-in offline fixture."""
    if db_path is not None:
        return normalize_db(domain, json.loads(Path(db_path).read_text(encoding="utf-8")))
    data_dir = resolve_domain_data_dir(domain, tau2_root)
    if data_dir is not None:
        return normalize_db(domain, json.loads((data_dir / "db.json").read_text(encoding="utf-8")))
    return builtin_fixture_db(domain)


def load_domain_tasks(
    domain: str,
    *,
    tasks_path: str | Path | None = None,
    tau2_root: str | Path | None = None,
) -> list[dict[str, Any]]:
    """Load real tau2-bench tasks.json if provided/present, else built-in offline fixtures."""
    if tasks_path is not None:
        return json.loads(Path(tasks_path).read_text(encoding="utf-8"))
    data_dir = resolve_domain_data_dir(domain, tau2_root)
    if data_dir is not None and (data_dir / "tasks.json").is_file():
        return json.loads((data_dir / "tasks.json").read_text(encoding="utf-8"))
    return builtin_fixture_tasks(domain)


def load_domain_splits(
    domain: str,
    *,
    tau2_root: str | Path | None = None,
) -> dict[str, list[str]]:
    data_dir = resolve_domain_data_dir(domain, tau2_root)
    if data_dir is not None and (data_dir / "split_tasks.json").is_file():
        return json.loads((data_dir / "split_tasks.json").read_text(encoding="utf-8"))
    tasks = builtin_fixture_tasks(domain)
    ids = [str(t["id"]) for t in tasks]
    return {"base": ids, "test": ids, "train": []}


def extract_initialization_actions(task: dict[str, Any] | None) -> list[dict[str, Any]]:
    """Extract `initial_state.initialization_actions` from a τ²-Bench task dict."""
    if not isinstance(task, dict):
        return []
    init_state = task.get("initial_state")
    if not isinstance(init_state, dict):
        return []
    actions = init_state.get("initialization_actions")
    if not isinstance(actions, list):
        return []
    return [dict(a) for a in actions if isinstance(a, dict)]


def load_task_initialization_actions(
    domain: str,
    task_id: str | None,
    *,
    tau2_root: str | Path | None = None,
    tasks_path: str | Path | None = None,
    init_actions_json: str | None = None,
) -> list[dict[str, Any]]:
    """Resolve initialization_actions from explicit JSON or a task_id in tasks.json."""
    actions: list[dict[str, Any]] = []
    if task_id is not None:
        tasks = load_domain_tasks(domain, tasks_path=tasks_path, tau2_root=tau2_root)
        task = next((t for t in tasks if str(t.get("id")) == str(task_id)), None)
        if task is None:
            raise ValueError(f"Task {task_id!r} not found in domain {domain!r}")
        actions.extend(extract_initialization_actions(task))
    if init_actions_json:
        parsed = json.loads(init_actions_json)
        if not isinstance(parsed, list):
            raise ValueError("init_actions_json must be a JSON array of action objects")
        for item in parsed:
            if not isinstance(item, dict) or "name" not in item:
                raise ValueError("Each initialization action must be an object with a 'name' key")
            actions.append(dict(item))
    return actions


def apply_initialization_actions(
    engine: Tau2DomainEngine, actions: list[dict[str, Any]] | None
) -> None:
    """Apply task initialization_actions deterministically to a Tau2DomainEngine."""
    for action in actions or ():
        name = action.get("name") or action.get("tool")
        if not name:
            continue
        engine.execute(str(name), dict(action.get("arguments") or {}))


def _obj_schema(
    properties: dict[str, Any],
    required: list[str] | tuple[str, ...] = (),
) -> dict[str, Any]:
    return {
        "type": "object",
        "properties": properties,
        "required": list(required),
        "additionalProperties": False,
    }


_PASSENGER_SCHEMA: dict[str, Any] = _obj_schema(
    {
        "first_name": {"type": "string", "description": "Passenger's first name."},
        "last_name": {"type": "string", "description": "Passenger's last name."},
        "dob": {"type": "string", "description": "Date of birth in YYYY-MM-DD format."},
    },
    ("first_name", "last_name", "dob"),
)

_FLIGHT_INFO_SCHEMA: dict[str, Any] = _obj_schema(
    {
        "flight_number": {"type": "string", "description": "Flight number, such as 'HAT001'."},
        "date": {"type": "string", "description": "Flight date in YYYY-MM-DD format."},
    },
    ("flight_number", "date"),
)

_AIRLINE_PAYMENT_SCHEMA: dict[str, Any] = _obj_schema(
    {
        "payment_id": {"type": "string", "description": "User payment method ID."},
        "amount": {"type": "integer", "description": "Payment amount in dollars."},
    },
    ("payment_id", "amount"),
)

_ADDRESS_PROPERTIES: dict[str, Any] = {
    "address1": {"type": "string", "description": "First line of the address, e.g. '123 Main St'."},
    "address2": {"type": "string", "description": "Second line of the address, e.g. 'Apt 1' or ''."},
    "city": {"type": "string", "description": "City name, e.g. 'San Francisco'."},
    "state": {"type": "string", "description": "State or province code, e.g. 'CA'."},
    "country": {"type": "string", "description": "Country name, e.g. 'USA'."},
    "zip": {"type": "string", "description": "Postal / ZIP code, e.g. '12345'."},
}


def tool_definitions(domain: str) -> list[dict[str, Any]]:
    """Return structured tool metadata + JSON Schema parameters matching official τ²-Bench."""
    if domain == "airline":
        specs: list[tuple[str, bool, str, dict[str, Any]]] = [
            (
                "book_reservation",
                True,
                "Book a new flight reservation and process payment.",
                _obj_schema(
                    {
                        "user_id": {"type": "string", "description": "User ID, such as 'sara_doe_496'."},
                        "origin": {"type": "string", "description": "Origin airport IATA code, such as 'SFO'."},
                        "destination": {"type": "string", "description": "Destination airport IATA code, such as 'JFK'."},
                        "flight_type": {
                            "type": "string",
                            "enum": ["one_way", "round_trip"],
                            "description": "Trip type: 'one_way' or 'round_trip'.",
                        },
                        "cabin": {
                            "type": "string",
                            "enum": ["basic_economy", "economy", "business"],
                            "description": "Cabin class.",
                        },
                        "flights": {
                            "type": "array",
                            "items": _FLIGHT_INFO_SCHEMA,
                            "description": "List of flight segments with flight_number and date.",
                        },
                        "passengers": {
                            "type": "array",
                            "items": _PASSENGER_SCHEMA,
                            "description": "List of passengers.",
                        },
                        "payment_methods": {
                            "type": "array",
                            "items": _AIRLINE_PAYMENT_SCHEMA,
                            "description": "List of payment methods and dollar amounts summing to total price.",
                        },
                        "total_baggages": {"type": "integer", "description": "Total number of bags."},
                        "nonfree_baggages": {"type": "integer", "description": "Number of paid bags."},
                        "insurance": {
                            "type": "string",
                            "enum": ["yes", "no"],
                            "description": "Whether travel insurance is included ('yes' or 'no').",
                        },
                    },
                    (
                        "user_id",
                        "origin",
                        "destination",
                        "flight_type",
                        "cabin",
                        "flights",
                        "passengers",
                        "payment_methods",
                        "total_baggages",
                        "nonfree_baggages",
                        "insurance",
                    ),
                ),
            ),
            (
                "calculate",
                False,
                "Calculate the result of a mathematical expression containing numbers, +, -, *, /, parentheses, and spaces.",
                _obj_schema(
                    {"expression": {"type": "string", "description": "Arithmetic expression, such as '2 + 2'."}},
                    ("expression",),
                ),
            ),
            (
                "cancel_reservation",
                True,
                "Cancel an existing reservation and issue payment refunds.",
                _obj_schema(
                    {"reservation_id": {"type": "string", "description": "Reservation ID, such as 'ZFA04Y'."}},
                    ("reservation_id",),
                ),
            ),
            (
                "get_flight_status",
                False,
                "Get the status of a flight on a specific date.",
                _obj_schema(
                    {
                        "flight_number": {"type": "string", "description": "Flight number, such as 'HAT001'."},
                        "date": {"type": "string", "description": "Flight date in YYYY-MM-DD format."},
                    },
                    ("flight_number", "date"),
                ),
            ),
            (
                "get_reservation_details",
                False,
                "Get the full details of a reservation by ID.",
                _obj_schema(
                    {"reservation_id": {"type": "string", "description": "Reservation ID, such as '8JX2WO'."}},
                    ("reservation_id",),
                ),
            ),
            (
                "get_user_details",
                False,
                "Get the details of a user, including their payment methods and reservations.",
                _obj_schema(
                    {"user_id": {"type": "string", "description": "User ID, such as 'sara_doe_496'."}},
                    ("user_id",),
                ),
            ),
            (
                "list_all_airports",
                False,
                "Return a list of all available airports (IATA code and city name).",
                _obj_schema({}),
            ),
            (
                "search_direct_flight",
                False,
                "Search for available direct flights between two airports on a specific date.",
                _obj_schema(
                    {
                        "origin": {"type": "string", "description": "Origin IATA code, such as 'JFK'."},
                        "destination": {"type": "string", "description": "Destination IATA code, such as 'LAX'."},
                        "date": {"type": "string", "description": "Date in YYYY-MM-DD format."},
                    },
                    ("origin", "destination", "date"),
                ),
            ),
            (
                "search_onestop_flight",
                False,
                "Search for available one-stop flights between two airports on a specific date.",
                _obj_schema(
                    {
                        "origin": {"type": "string", "description": "Origin IATA code, such as 'JFK'."},
                        "destination": {"type": "string", "description": "Destination IATA code, such as 'LAX'."},
                        "date": {"type": "string", "description": "Date in YYYY-MM-DD format."},
                    },
                    ("origin", "destination", "date"),
                ),
            ),
            (
                "send_certificate",
                True,
                "Send a compensation certificate of the given dollar amount to a user.",
                _obj_schema(
                    {
                        "user_id": {"type": "string", "description": "User ID, such as 'sara_doe_496'."},
                        "amount": {"type": "integer", "description": "Certificate amount in dollars."},
                    },
                    ("user_id", "amount"),
                ),
            ),
            (
                "transfer_to_human_agents",
                True,
                "Transfer the user to a human agent with a summary of the user's issue.",
                _obj_schema(
                    {"summary": {"type": "string", "description": "Summary of the user's issue."}},
                    ("summary",),
                ),
            ),
            (
                "update_reservation_baggages",
                True,
                "Update baggage counts of a reservation and charge any additional baggage fee.",
                _obj_schema(
                    {
                        "reservation_id": {"type": "string", "description": "Reservation ID, such as 'ZFA04Y'."},
                        "total_baggages": {"type": "integer", "description": "Updated total baggage count."},
                        "nonfree_baggages": {"type": "integer", "description": "Updated non-free baggage count."},
                        "payment_id": {"type": "string", "description": "User payment method ID for any fee."},
                    },
                    ("reservation_id", "total_baggages", "nonfree_baggages", "payment_id"),
                ),
            ),
            (
                "update_reservation_flights",
                True,
                "Update flight segments and cabin class of a reservation (pass all segments of the entire new reservation).",
                _obj_schema(
                    {
                        "reservation_id": {"type": "string", "description": "Reservation ID, such as 'ZFA04Y'."},
                        "cabin": {
                            "type": "string",
                            "enum": ["basic_economy", "economy", "business"],
                            "description": "Cabin class of the reservation.",
                        },
                        "flights": {
                            "type": "array",
                            "items": _FLIGHT_INFO_SCHEMA,
                            "description": "All flight segments in the updated reservation.",
                        },
                        "payment_id": {"type": "string", "description": "User payment method ID for price difference."},
                    },
                    ("reservation_id", "cabin", "flights", "payment_id"),
                ),
            ),
            (
                "update_reservation_passengers",
                True,
                "Update the passenger details on a reservation (passenger count must remain unchanged).",
                _obj_schema(
                    {
                        "reservation_id": {"type": "string", "description": "Reservation ID, such as 'ZFA04Y'."},
                        "passengers": {
                            "type": "array",
                            "items": _PASSENGER_SCHEMA,
                            "description": "Updated passenger objects.",
                        },
                    },
                    ("reservation_id", "passengers"),
                ),
            ),
        ]
    elif domain == "retail":
        specs = [
            (
                "calculate",
                False,
                "Calculate the result of a mathematical expression containing numbers, +, -, *, /, parentheses, and spaces.",
                _obj_schema(
                    {"expression": {"type": "string", "description": "Arithmetic expression, such as '2 + 2'."}},
                    ("expression",),
                ),
            ),
            (
                "cancel_pending_order",
                True,
                "Cancel a pending order and refund its payment methods.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        "reason": {
                            "type": "string",
                            "enum": ["no longer needed", "ordered by mistake"],
                            "description": "Cancellation reason.",
                        },
                    },
                    ("order_id", "reason"),
                ),
            ),
            (
                "exchange_delivered_order_items",
                True,
                "Exchange items in a delivered order for new variants of the same product.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        "item_ids": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Item IDs to be exchanged.",
                        },
                        "new_item_ids": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Replacement item IDs matching each position in item_ids.",
                        },
                        "payment_method_id": {"type": "string", "description": "Payment method ID for price difference."},
                    },
                    ("order_id", "item_ids", "new_item_ids", "payment_method_id"),
                ),
            ),
            (
                "find_user_id_by_email",
                False,
                "Find a customer user_id by email address.",
                _obj_schema(
                    {"email": {"type": "string", "description": "Customer email address."}},
                    ("email",),
                ),
            ),
            (
                "find_user_id_by_name_zip",
                False,
                "Find a customer user_id by first name, last name, and zip code.",
                _obj_schema(
                    {
                        "first_name": {"type": "string", "description": "Customer first name."},
                        "last_name": {"type": "string", "description": "Customer last name."},
                        "zip": {"type": "string", "description": "Customer ZIP code."},
                    },
                    ("first_name", "last_name", "zip"),
                ),
            ),
            (
                "get_item_details",
                False,
                "Get the inventory details of a specific item variant by item_id.",
                _obj_schema(
                    {"item_id": {"type": "string", "description": "Variant item ID, e.g. '1008292230'."}},
                    ("item_id",),
                ),
            ),
            (
                "get_order_details",
                False,
                "Get the status and full details of an order by order_id.",
                _obj_schema(
                    {"order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."}},
                    ("order_id",),
                ),
            ),
            (
                "get_product_details",
                False,
                "Get product metadata and all variant details by product_id.",
                _obj_schema(
                    {"product_id": {"type": "string", "description": "Product ID, e.g. '6086499569'."}},
                    ("product_id",),
                ),
            ),
            (
                "get_user_details",
                False,
                "Get the details of a user, including payment methods and order IDs.",
                _obj_schema(
                    {"user_id": {"type": "string", "description": "User ID, e.g. 'sara_doe_496'."}},
                    ("user_id",),
                ),
            ),
            (
                "list_all_product_types",
                False,
                "List the name and product_id of all product types in the store.",
                _obj_schema({}),
            ),
            (
                "modify_pending_order_address",
                True,
                "Modify the shipping address of a pending order.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        **_ADDRESS_PROPERTIES,
                    },
                    ("order_id", "address1", "address2", "city", "state", "country", "zip"),
                ),
            ),
            (
                "modify_pending_order_items",
                True,
                "Modify items in a pending order to new variants of the same product type.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        "item_ids": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Existing item IDs to replace.",
                        },
                        "new_item_ids": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "New item IDs matching each position in item_ids.",
                        },
                        "payment_method_id": {"type": "string", "description": "Payment method ID for price difference."},
                    },
                    ("order_id", "item_ids", "new_item_ids", "payment_method_id"),
                ),
            ),
            (
                "modify_pending_order_payment",
                True,
                "Modify the payment method of a pending order.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        "payment_method_id": {"type": "string", "description": "New payment method ID."},
                    },
                    ("order_id", "payment_method_id"),
                ),
            ),
            (
                "modify_user_address",
                True,
                "Modify the default shipping address of a user.",
                _obj_schema(
                    {
                        "user_id": {"type": "string", "description": "User ID, e.g. 'sara_doe_496'."},
                        **_ADDRESS_PROPERTIES,
                    },
                    ("user_id", "address1", "address2", "city", "state", "country", "zip"),
                ),
            ),
            (
                "return_delivered_order_items",
                True,
                "Request a return for items in a delivered order.",
                _obj_schema(
                    {
                        "order_id": {"type": "string", "description": "Order ID including leading '#', e.g. '#W0000000'."},
                        "item_ids": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Item IDs to return.",
                        },
                        "payment_method_id": {"type": "string", "description": "Refund payment method ID."},
                    },
                    ("order_id", "item_ids", "payment_method_id"),
                ),
            ),
            (
                "transfer_to_human_agents",
                True,
                "Transfer the user to a human agent with a summary of the user's issue.",
                _obj_schema(
                    {"summary": {"type": "string", "description": "Summary of the user's issue."}},
                    ("summary",),
                ),
            ),
        ]
    else:
        raise ValueError(f"Unsupported domain: {domain}")
    return [
        {
            "name": name,
            "mutating": mutating,
            "description": desc,
            "parameters": params,
        }
        for name, mutating, desc, params in specs
    ]
