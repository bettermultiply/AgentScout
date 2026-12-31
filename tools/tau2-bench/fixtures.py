"""Built-in zero-network deterministic Airline and Retail fixtures for offline τ²-Bench tests."""
from __future__ import annotations

from typing import Any


# ---- Built-in zero-network deterministic fixtures ----

def raw_fixture_db(domain: str) -> dict[str, Any]:
    """Return a compact, deterministic Airline or Retail DB for offline testing."""
    if domain == "airline":
        return (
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
            }
        )
    if domain == "retail":
        return (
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
            }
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


