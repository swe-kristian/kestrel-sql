name: Feature request
description: Propose a SQL, planner, or storage change.
title: "[Feature] "
labels: ["enhancement"]
body:
  - type: textarea
    id: problem
    attributes:
      label: Problem
      description: What are you trying to do, and why does the current engine make it hard?
    validations:
      required: true
  - type: textarea
    id: proposal
    attributes:
      label: Proposed change
      description: The SQL or API shape you want.
    validations:
      required: true
  - type: textarea
    id: alternatives
    attributes:
      label: Alternatives considered
      description: What else you tried or rejected, and why.
  - type: textarea
    id: compatibility
    attributes:
      label: Compatibility
      description: Does this change the SQL grammar, the page format, or the WAL format?
